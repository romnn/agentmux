//! What an ACP agent is asked and answered, by the real driver against an agent that is a shell
//! script.
//!
//! The whole life of a consultation with a real agent is in `opencode_model.rs`.

#![cfg(unix)]

mod scripted;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use googletest::prelude::*;
use indoc::indoc;
use serde_json::{Value, json};

use scripted::cli::Agentmux;

/// An agent that writes every line it reads to a file in its home, `got` with its argument.
///
/// Its argument says how it behaves: `login` refuses a session until the user has logged in, `old`
/// speaks another version, `plain` offers nothing to choose, `late` is still finding its models as a
/// session begins, `dies` exits at its prompt, `loads` can go on with a session, which it replays
/// first and says no settings of, and without one it works, asking for permission three times.
const AGENT: &str = indoc! {r#"
    #!/bin/sh
    options='[{"id":"m","category":"model","name":"Model","type":"select","currentValue":"small","options":[{"value":"small","name":"Small"},{"value":"large","name":"Large"}]},{"id":"t","category":"thought_level","name":"Thinking","type":"select","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]'
    [ "$1" = plain ] && options='[]'
    first=$options
    [ "$1" = late ] && first='[{"id":"m","category":"model","name":"Model","type":"select","currentValue":"small","options":[{"value":"small","name":"Small"}]}]'
    sessions=false
    [ "$1" = loads ] && sessions=true
    version=1
    [ "$1" = old ] && version=0
    log="$HOME/got$1"

    answer() {
      printf '{"jsonrpc":"2.0","id":%s,%s}\n' "$(printf '%s\n' "$line" | sed -n 's/.*"id":\([^,}]*\).*/\1/p')" "$1"
    }

    update() {
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":%s}}\n' "$1"
    }

    ask() {
      printf '{"jsonrpc":"2.0","id":%s,"method":"session/request_permission","params":{"sessionId":"s1","toolCall":%s,"options":%s}}\n' "$1" "$2" "$3"
      IFS= read -r got && printf '%s\n' "$got" >> "$log"
    }

    while IFS= read -r line; do
      printf '%s\n' "$line" >> "$log"
      case "$line" in
        *'"initialize"'*) answer "\"result\":{\"protocolVersion\":$version,\"agentCapabilities\":{\"loadSession\":$sessions},\"agentInfo\":{\"name\":\"mini\",\"version\":\"3\"}}" ;;
        *'"session/new"'*)
          case "$1" in
            login) answer '"error":{"code":-32000,"message":"Authentication required"}' ;;
            *) answer "\"result\":{\"sessionId\":\"s1\",\"configOptions\":$first}" ;;
          esac ;;
        *'"session/load"'*)
          update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"OLD WORDS"}}'
          answer '"result":{}' ;;
        *'"session/set_config_option"'*)
          case "$line" in
            *'"huge"'* | *'"max"'*) answer '"error":{"code":-32602,"message":"no such choice"}' ;;
            *) answer "\"result\":{\"configOptions\":$options}" ;;
          esac ;;
        *'"session/prompt"'*)
          [ "$1" = dies ] && exit 3
          prompt=$line
          update '{"sessionUpdate":"tool_call","toolCallId":"r","title":"Read notes.txt","kind":"read"}'
          ask 50 '{"toolCallId":"r"}' '[{"optionId":"yes","name":"Yes","kind":"allow_once"},{"optionId":"no","name":"No","kind":"reject_once"}]'
          update '{"sessionUpdate":"tool_call","toolCallId":"w","title":"Write notes.txt","kind":"edit"}'
          ask 51 '{"toolCallId":"w"}' '[{"optionId":"yes","name":"Yes","kind":"allow_once"},{"optionId":"never","name":"Never","kind":"reject_always"}]'
          ask 52 '{"toolCallId":"x","kind":"execute"}' '[{"optionId":"yes","name":"Yes","kind":"allow_once"},{"optionId":"no","name":"No","kind":"reject_once"}]'
          update '{"sessionUpdate":"tool_call_update","toolCallId":"w","status":"failed"}'
          update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"The sky is teal."}}'
          line=$prompt
          answer '"result":{"stopReason":"end_turn"}' ;;
      esac
    done
"#};

/// The binary on a store under `dir`, whose machine file names the agent once for each way it
/// behaves, and a checkout to consult in.
fn harness(dir: &Path) -> Result<(Agentmux, PathBuf)> {
    let checkout = dir.join("checkout");
    std::fs::create_dir_all(&checkout).or_fail()?;
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).or_fail()?;
    let agent = bin.join("mini-agent");
    std::fs::write(&agent, AGENT).or_fail()?;
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).or_fail()?;
    let machine = indoc! {r#"
        [acp_agents.mini]
        command = "mini-agent"

        [acp_agents.plain]
        command = "mini-agent"
        args = ["plain"]

        [acp_agents.late]
        command = "mini-agent"
        args = ["late"]

        [acp_agents.login]
        command = "mini-agent"
        args = ["login"]

        [acp_agents.old]
        command = "mini-agent"
        args = ["old"]

        [acp_agents.loads]
        command = "mini-agent"
        args = ["loads"]

        [acp_agents.dies]
        command = "mini-agent"
        args = ["dies"]
    "#};
    Ok((Agentmux::new(dir, machine, &bin, [])?, checkout))
}

/// Ask `model` with `options`, and return the exit status of a wait for the turn and the
/// transcript it printed.
async fn ask(
    agentmux: &Agentmux,
    checkout: &Path,
    model: &str,
    options: &[&str],
) -> Result<(Option<i32>, String)> {
    let delegate = ["--delegate", "acp", "--model", model];
    let id = agentmux
        .start(
            checkout,
            &[&delegate[..], options, &["What colour is it?"]].concat(),
        )
        .await?;
    let wait = ["wait", &id, "--turn", "1", "--timeout", "60s"];
    let waited = agentmux.run(checkout, &wait).await?;
    Ok((waited.code, waited.stdout))
}

/// An agent that asks may read and may not write, whichever of its two messages says what a tool
/// call does and whichever refusal it offers; the model and the effort are set as it names them.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_is_allowed_to_read_alone() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, checkout) = harness(root.path())?;

    let (code, transcript) = ask(&agentmux, &checkout, "mini/large", &["--effort", "high"]).await?;

    assert_that!(code, some(eq(0)), "{transcript}");
    expect_that!(transcript, contains_substring("The sky is teal."));
    expect_that!(
        transcript,
        contains_substring("a tool call failed: Write notes.txt")
    );
    let got = std::fs::read_to_string(root.path().join("home/got")).or_fail()?;
    let got: Vec<Value> = got
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let set = |line: &Value| {
        let params = line.get("params")?;
        Some((
            params.get("configId")?.clone(),
            params.get("value")?.clone(),
        ))
    };
    expect_that!(
        got.iter().filter_map(set).collect::<Vec<_>>(),
        elements_are![
            eq(&(json!("m"), json!("large"))),
            eq(&(json!("t"), json!("high")))
        ]
    );
    let chosen = |line: &Value| line.pointer("/result/outcome/optionId").cloned();
    expect_that!(
        got.iter().filter_map(chosen).collect::<Vec<_>>(),
        elements_are![eq(&json!("yes")), eq(&json!("never")), eq(&json!("no"))]
    );
    Ok(())
}

/// An agent still finding its models as a session begins is asked for one it has not offered yet,
/// and then for an effort it offers only by then.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_is_asked_for_a_model_it_has_not_offered_yet() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, checkout) = harness(root.path())?;

    let (code, transcript) = ask(&agentmux, &checkout, "late/large", &["--effort", "high"]).await?;

    assert_that!(code, some(eq(0)), "{transcript}");
    let got = std::fs::read_to_string(root.path().join("home/gotlate")).or_fail()?;
    expect_that!(got, contains_substring(r#""value":"large""#));
    expect_that!(got, contains_substring(r#""value":"high""#));
    Ok(())
}

/// A turn an agent cannot take fails before its question is asked, saying what the agent offers or
/// what it needs.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_an_agent_cannot_take_says_why() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, checkout) = harness(root.path())?;
    for (model, options, why) in [
        (
            "mini/huge",
            &[][..],
            "no such choice (`mini` was asked for the model `huge` and had offered small, large)",
        ),
        (
            "mini",
            &["--effort", "max"],
            "no such choice (`mini` was asked for the effort `max` and had offered low, high)",
        ),
        (
            "plain/small",
            &[],
            "`plain` does not let a caller choose the model; ask without one",
        ),
        ("login", &[], "`login` wants a login"),
        ("old", &[], "only supports ACP protocol version 1"),
        (
            "dies",
            &[],
            "`dies` exited while the turn was still running",
        ),
    ] {
        let (code, transcript) = ask(&agentmux, &checkout, model, options).await?;
        expect_that!(code, some(eq(10)), "{model}");
        expect_that!(transcript, contains_substring(why), "{model}");
    }
    // Neither refused choice was followed by the question.
    let got = std::fs::read_to_string(root.path().join("home/got")).or_fail()?;
    expect_that!(got.matches(r#""session/set_config_option""#).count(), eq(2));
    expect_that!(got, not(contains_substring(r#""session/prompt""#)));
    Ok(())
}

/// A follow-up loads the session of an agent that offers no other way to go on with it, though the
/// agent then says nothing of the model and the effort the session keeps, and shows nothing of what
/// the agent replays.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
async fn a_loaded_session_is_not_shown_again() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, checkout) = harness(root.path())?;
    let question = "What colour is it?";
    let delegate = ["--delegate", "acp", "--model", "loads/large"];
    let start = [&delegate[..], &["--effort", "high", question]].concat();
    let id = agentmux.start(&checkout, &start).await?;
    agentmux
        .run(&checkout, &["wait", &id, "--turn", "1"])
        .await?;

    let follow_up = ["follow-up", &id, "And at night?", "--wait", "0"];
    agentmux.run(&checkout, &follow_up).await?;
    let waited = agentmux
        .run(&checkout, &["wait", &id, "--turn", "2", "--timeout", "60s"])
        .await?;

    assert_that!(waited.code, some(eq(0)), "{waited:?}");
    let transcript = std::fs::read_to_string(agentmux.run_dir(&id).join("transcript.md"));
    let transcript = transcript.or_fail()?;
    expect_that!(transcript.matches("The sky is teal.").count(), eq(2));
    expect_that!(transcript, not(contains_substring("OLD WORDS")));
    let got = std::fs::read_to_string(root.path().join("home/gotloads")).or_fail()?;
    expect_that!(got.matches(r#""session/load""#).count(), eq(1));
    Ok(())
}

/// The models of every agent are listed under its name, with the efforts of the one it starts with
/// and that it takes no follow-up, and an agent that cannot be asked is named with the reason.
#[gtest]
#[tokio::test(flavor = "multi_thread")]
async fn the_agents_say_what_they_offer() -> Result<()> {
    let root = tempfile::tempdir().or_fail()?;
    let (agentmux, checkout) = harness(root.path())?;

    let catalog = agentmux
        .json(&checkout, &["models", "--delegate", "acp"])
        .await?;

    let models = catalog.get("models").and_then(Value::as_array).or_fail()?;
    let listed = |id: &str| models.iter().find(|model| model["model"] == id);
    assert_that!(
        listed("mini"),
        some(eq(&json!({
            "model": "mini", "name": "mini 3", "no_follow_ups": true, "efforts": ["low", "high"],
        })))
    );
    assert_that!(
        listed("mini/large"),
        some(eq(&json!({"model": "mini/large", "no_follow_ups": true})))
    );
    assert_that!(
        catalog.get("incomplete").and_then(Value::as_str),
        some(eq(
            "login: it refused: Authentication required; old: the agent does not speak version 1 \
             of ACP"
        ))
    );
    // Asked for a session only once it has said which version it speaks.
    let got = std::fs::read_to_string(root.path().join("home/gotold")).or_fail()?;
    expect_that!(got, not(contains_substring("session/new")));
    Ok(())
}
