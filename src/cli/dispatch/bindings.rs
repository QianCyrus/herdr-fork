use clap::{ArgMatches, Command};

use crate::api::schema::dispatch::{
    DispatchCancelProjection, DispatchListProjection, DispatchSendProjection,
};
use crate::api::schema::{Method, Request};
use crate::cli::projection::{self, cli_projection, optional_text, Field, Input, Leaf, ParseError};

const SEND_AFTER_HELP: &str = "An idle or done agent receives the prompt at once. A working agent receives it after its current turn settles; until then it waits in the queue (at most 5 per agent, expiring after 2 hours). A blocked or unknown agent, or a pane without an agent in the foreground, is rejected before any input is sent. Text must be plain: newlines and tabs are kept, any other control character is rejected, and the limit is 4000 characters. Each agent accepts at most 3 prompts per minute.\n\nWithout --origin, the calling pane ($HERDR_PANE_ID) is the sender.";

pub(crate) fn target() -> Input<String> {
    crate::cli::agent::bindings::target()
}

pub(crate) fn text() -> Input<String> {
    crate::cli::agent::bindings::text_position("text", "TEXT", 1).verbatim()
}

pub(crate) fn origin() -> Input<Option<String>> {
    Input::value("origin", "PANE_ID", |slot, value| {
        *slot = Some(super::super::normalize_pane_id(value));
        Ok(())
    })
    .help("Sender pane; a dispatch to this pane is rejected")
}

pub(crate) fn all() -> Input<bool> {
    Input::flag("all", |slot, _| {
        *slot = true;
        Ok(())
    })
    .help("Include recently delivered, cancelled, expired, and failed dispatches")
}

pub(crate) fn dispatch_id() -> Input<String> {
    crate::cli::agent::bindings::text_position("dispatch_id", "DISPATCH_ID", 0)
}

const LEAVES: [Leaf; 3] = [
    Leaf {
        name: "send",
        about: "Deliver a plain-text prompt to an agent, queueing it while the agent works",
        id: "cli:dispatch:send",
        arguments: DispatchSendProjection::arguments,
        method: |matches| DispatchSendProjection::from_matches(matches).map(Method::DispatchSend),
    },
    Leaf {
        name: "list",
        about: "List queued dispatches",
        id: "cli:dispatch:list",
        arguments: DispatchListProjection::arguments,
        method: |matches| DispatchListProjection::from_matches(matches).map(Method::DispatchList),
    },
    Leaf {
        name: "cancel",
        about: "Cancel a queued dispatch",
        id: "cli:dispatch:cancel",
        arguments: DispatchCancelProjection::arguments,
        method: |matches| {
            DispatchCancelProjection::from_matches(matches).map(Method::DispatchCancel)
        },
    },
];

pub(crate) struct Start {
    pub(crate) model: Option<String>,
    pub(crate) dry_run: bool,
}

cli_projection! {
    StartProjection for Start {
        model => Field::new(None).input(optional_text("model", "MODEL")
            .help("Claude model for the dispatcher, for example sonnet")),
        dry_run => Field::new(false).input(Input::flag("dry-run", |slot, _| { *slot = true; Ok(()) })
            .help("Print the dispatcher command and tool configuration without starting it")),
    }
}

pub(crate) struct Open {
    pub(crate) label: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) fresh: bool,
}

cli_projection! {
    OpenProjection for Open {
        label => Field::new(None).input(optional_text("label", "LABEL")
            .help("Label of the dispatcher workspace (default: dispatch)")),
        model => Field::new(None).input(optional_text("model", "MODEL")
            .help("Claude model for the dispatcher, for example sonnet")),
        fresh => Field::new(false).input(Input::flag("fresh", |slot, _| { *slot = true; Ok(()) })
            .help("Start a new dispatcher conversation and close idle earlier ones")),
    }
}

pub(crate) struct Log {
    pub(crate) limit: Option<u32>,
}

cli_projection! {
    LogProjection for Log {
        limit => Field::new(None).input(Input::value("limit", "N", |slot, value| {
            *slot = Some(super::super::parse_u32_flag("--limit", value)?);
            Ok(())
        }).help("Print at most N records (default: 50)")),
    }
}

pub(crate) enum Operation {
    Api(Box<Request>),
    Start(Start),
    Open(Open),
    Mcp,
    Log(Log),
}

pub(crate) fn command() -> Command {
    Command::new("dispatch")
        .about("Deliver prompts to agents without interrupting them")
        .subcommand_required(true)
        .subcommands(LEAVES.iter().map(|leaf| match leaf.name {
            "send" => leaf
                .command()
                .override_usage("herdr dispatch send <TARGET> <TEXT> [OPTIONS]")
                .after_help(SEND_AFTER_HELP),
            "cancel" => leaf
                .command()
                .override_usage("herdr dispatch cancel <DISPATCH_ID>"),
            _ => leaf.command(),
        }))
        .subcommand(
            projection::command("log", LogProjection::arguments())
                .about("Print the dispatch audit log of this session"),
        )
        .subcommand(
            projection::command("start", StartProjection::arguments())
                .about("Run the restricted dispatcher agent in this terminal")
                .after_help("The dispatcher is Claude Code with every built-in tool removed. Its only tools list and read terminals and submit prompts through `herdr dispatch send`; each submission asks for your approval."),
        )
        .subcommand(
            projection::command("open", OpenProjection::arguments())
                .about("Open the dispatcher workspace, starting the dispatcher when it is not running")
                .after_help("Reuses the workspace with this label when it already runs a dispatcher; otherwise it opens a new terminal there and runs `herdr dispatch start` in it."),
        )
        .subcommand(
            projection::command("mcp", Vec::new())
                .about("Serve the dispatcher tools to an MCP client over stdio"),
        )
}

pub(crate) fn parse(args: &[String]) -> Result<Operation, ParseError> {
    projection::parse(command().bin_name("herdr dispatch"), args, |matches| {
        let (name, matches) = matches
            .subcommand()
            .ok_or_else(|| ParseError::Usage("missing dispatch command".into()))?;
        Ok(match name {
            "start" => Operation::Start(StartProjection::from_matches(matches)?),
            "open" => Operation::Open(OpenProjection::from_matches(matches)?),
            "mcp" => Operation::Mcp,
            "log" => Operation::Log(LogProjection::from_matches(matches)?),
            _ => Operation::Api(Box::new(api_request(name, matches)?)),
        })
    })
}

fn api_request(name: &str, matches: &ArgMatches) -> Result<Request, ParseError> {
    let leaf = LEAVES
        .iter()
        .find(|leaf| leaf.name == name)
        .ok_or_else(|| ParseError::Usage(format!("unknown dispatch command: {name}")))?;
    Ok(Request {
        id: leaf.id.into(),
        method: (leaf.method)(matches)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Operation, ParseError> {
        parse(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
    }

    fn request_json(args: &[&str]) -> serde_json::Value {
        match parse_args(args) {
            Ok(Operation::Api(request)) => serde_json::to_value(*request).unwrap(),
            _ => panic!("expected an API request for {args:?}"),
        }
    }

    #[test]
    fn api_leaves_project_to_dispatch_requests() {
        assert_eq!(
            request_json(&["send", "reviewer", "fix the login button"]),
            serde_json::json!({"id": "cli:dispatch:send", "method": "dispatch.send", "params": {"target": "reviewer", "text": "fix the login button"}})
        );
        assert_eq!(
            request_json(&["send", "w1:p2", "--literal text", "--origin", "w1:p1"]),
            serde_json::json!({"id": "cli:dispatch:send", "method": "dispatch.send", "params": {"target": "w1:p2", "text": "--literal text", "origin": "w1:p1"}})
        );
        assert_eq!(
            request_json(&["list"]),
            serde_json::json!({"id": "cli:dispatch:list", "method": "dispatch.list", "params": {}})
        );
        assert_eq!(
            request_json(&["list", "--all"]),
            serde_json::json!({"id": "cli:dispatch:list", "method": "dispatch.list", "params": {"all": true}})
        );
        assert_eq!(
            request_json(&["cancel", "d3"]),
            serde_json::json!({"id": "cli:dispatch:cancel", "method": "dispatch.cancel", "params": {"dispatch_id": "d3"}})
        );
    }

    #[test]
    fn local_leaves_parse_their_options() {
        let Ok(Operation::Start(start)) = parse_args(&["start", "--model", "sonnet", "--dry-run"])
        else {
            panic!("expected start");
        };
        assert_eq!(start.model.as_deref(), Some("sonnet"));
        assert!(start.dry_run);
        assert!(matches!(parse_args(&["mcp"]), Ok(Operation::Mcp)));
        let Ok(Operation::Open(open)) = parse_args(&["open", "--label", "调度台"]) else {
            panic!("expected open");
        };
        assert_eq!(open.label.as_deref(), Some("调度台"));
        assert_eq!(open.model, None);
        assert!(!open.fresh);
        let Ok(Operation::Log(log)) = parse_args(&["log", "--limit", "5"]) else {
            panic!("expected log");
        };
        assert_eq!(log.limit, Some(5));
    }

    #[test]
    fn invalid_grammar_is_rejected_before_transport() {
        for args in [
            vec![],
            vec!["unknown"],
            vec!["send"],
            vec!["send", "reviewer"],
            vec!["send", "reviewer", "text", "extra"],
            vec!["send", "reviewer", "text", "--origin"],
            vec!["cancel"],
            vec!["list", "extra"],
            vec!["log", "--limit", "many"],
            vec!["mcp", "extra"],
            vec!["start", "--model"],
            vec!["open", "--label"],
            vec!["open", "extra"],
        ] {
            assert!(parse_args(&args).is_err(), "argv: {args:?}");
        }
        command().debug_assert();
    }
}
