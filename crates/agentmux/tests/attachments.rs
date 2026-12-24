//! What a store does with the images a question is asked with, and which it refuses.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentmux::delegate::{Delegate, PermissionOptions, SandboxMode, Vendor};
use agentmux::run::{ListFilter, Retention, RunStatus, RunStore, StartRequest};
use agentmux::testing::{Script, ScriptedLauncher};
use googletest::prelude::*;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nthe rest";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0the rest";

/// A store that launches scripted CLIs, and a directory for the caller's files beside it.
struct Machine {
    dir: tempfile::TempDir,
    launcher: Arc<ScriptedLauncher>,
    store: RunStore,
}

impl Machine {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir().or_fail()?;
        // Apart from the store, which a delegate that writes may not reach.
        std::fs::create_dir(dir.path().join("project")).or_fail()?;
        let launcher = Arc::new(ScriptedLauncher::new([Script::completed(
            indoc::indoc! {r#"
            {"type":"thread.started","thread_id":"01a0"}
            {"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"A cat."}}
            {"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}
        "#},
        )]));
        let env = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            (
                "HOME".to_owned(),
                dir.path().join("home").display().to_string(),
            ),
        ]);
        let store = RunStore::open(
            dir.path().join("state"),
            Arc::clone(&launcher) as Arc<_>,
            env,
        )
        .or_fail()?;
        Ok(Self {
            dir,
            launcher,
            store,
        })
    }

    fn file(&self, name: &str, content: &[u8]) -> Result<PathBuf> {
        let path = self.dir.path().join(name);
        std::fs::write(&path, content).or_fail()?;
        Ok(path)
    }

    /// Ask a `vendor` delegate with `attachments`: the status, or the refusal.
    fn ask(
        &self,
        vendor: Vendor,
        sandbox: Option<SandboxMode>,
        attachments: Vec<PathBuf>,
    ) -> Result<std::result::Result<RunStatus, String>> {
        let options = PermissionOptions {
            sandbox,
            ..PermissionOptions::default()
        };
        let model = match vendor {
            Vendor::Opencode => "ollama/tiny",
            _ => "a-model",
        };
        let asked = self.store.start(&StartRequest {
            delegate: Delegate::from_parts(vendor, model, None, None, options).or_fail()?,
            question: "What is this?".to_owned(),
            attachments,
            cwd: self.dir.path().join("project"),
            retention: Retention::Ttl,
            env: BTreeMap::new(),
            billing: None,
            force_codex_exec: false,
            label: None,
        });
        Ok(asked.map_err(|refusal| refusal.to_string()))
    }

    /// The refusal of a question asked with `attachments`, which must leave no consultation.
    fn refused(
        &self,
        vendor: Vendor,
        sandbox: Option<SandboxMode>,
        attachments: Vec<PathBuf>,
    ) -> Result<String> {
        let refusal = self.ask(vendor, sandbox, attachments)?.err().or_fail()?;
        verify_that!(
            self.store.list(10, &ListFilter::default()).or_fail()?,
            is_empty()
        )?;
        verify_that!(self.launcher.launches(), is_empty())?;
        Ok(refusal)
    }
}

/// The delegate gets the store's own copies, in the caller's order and typed by what they hold,
/// and the transcript names the caller's files under the question.
#[gtest]
fn a_question_is_launched_with_copies_of_its_images() -> Result<()> {
    let machine = Machine::new()?;
    let first = machine.file("misnamed.txt", PNG)?;
    let second = machine.file("photo.jpeg", JPEG)?;

    let status = machine
        .ask(Vendor::Codex, None, vec![first, second])?
        .or_fail()?;

    let launches = machine.launcher.launches();
    let images: Vec<&Path> = launches
        .first()
        .or_fail()?
        .args
        .iter()
        .filter_map(|argument| argument.strip_prefix("--image="))
        .map(Path::new)
        .collect();
    assert_that!(images, len(eq(2)));
    let copies: Vec<(String, Vec<u8>)> = images
        .iter()
        .map(|image| {
            let name = image.file_name().unwrap_or_default();
            let name = name.to_string_lossy().into_owned();
            std::fs::read(image).map(|content| (name, content))
        })
        .collect::<std::io::Result<_>>()
        .or_fail()?;
    assert_that!(
        copies,
        elements_are![(eq("1.png"), eq(PNG)), (eq("2.jpg"), eq(JPEG))]
    );
    // The question itself is still read from stdin, which the last argument says.
    assert_that!(
        launches.first().or_fail()?.args.last(),
        some(eq(&"-".to_owned()))
    );

    let transcript = std::fs::read_to_string(&status.transcript_path).or_fail()?;
    assert_that!(
        transcript,
        contains_substring(indoc::indoc! {"

            > **Attached:** misnamed.txt (image/png, 16 bytes)

            > **Attached:** photo.jpeg (image/jpeg, 12 bytes)
        "})
    );
    Ok(())
}

/// A file no delegate could be shown is refused by name before anything is started.
#[gtest]
fn a_file_that_is_no_image_is_refused() -> Result<()> {
    let machine = Machine::new()?;
    let image = machine.file("shot.png", PNG)?;
    let text = machine.file("build.log", b"error: it broke")?;
    let half = machine.file("half.png", &[PNG, &vec![0; 6 << 20]].concat())?;

    for (attachments, refusal) in [
        (vec![image, text], "build.log is neither a PNG nor a JPEG"),
        (vec![machine.dir.path().to_path_buf()], "is not a file"),
        (
            vec![machine.dir.path().join("gone.png")],
            "cannot read the attachment",
        ),
        // Each fits alone.
        (vec![half.clone(), half], "more than 10 MiB together"),
    ] {
        expect_that!(
            machine.refused(Vendor::Codex, None, attachments)?,
            contains_substring(refusal)
        );
    }
    Ok(())
}

/// A launch that carries text alone refuses the images and says why, rather than asking the
/// question without them.
#[gtest]
fn a_launch_that_cannot_carry_images_refuses_them() -> Result<()> {
    let mut machine = Machine::new()?;
    let image = machine.file("shot.png", PNG)?;

    // Without a supervisor, a Claude turn reads its question as plain text.
    expect_that!(
        machine.refused(Vendor::Claude, None, vec![image.clone()])?,
        contains_substring("claude was not asked: images are attached")
    );
    machine.store = machine.store.with_driver("/opt/agentmux");
    expect_that!(
        machine.refused(
            Vendor::Agy,
            Some(SandboxMode::WorkspaceWrite),
            vec![image.clone()]
        )?,
        contains_substring("agy takes them over ACP alone")
    );
    expect_that!(
        machine.refused(Vendor::Opencode, None, vec![image])?,
        contains_substring("agentmux does not hand images to opencode")
    );
    Ok(())
}
