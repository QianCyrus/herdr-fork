//! `herdr dispatch`: prompt delivery that never interrupts an agent, and the
//! restricted dispatcher agent built on it.

use crate::api::schema::{ErrorBody, ErrorResponse, Method, Request};

pub(crate) mod bindings;
mod launch;
mod mcp;

pub(crate) use launch::spawn_fresh_on_launch;

const DEFAULT_LOG_LIMIT: u32 = 50;

pub(crate) fn command() -> clap::Command {
    bindings::command()
}

pub(super) fn run_dispatch_command(args: &[String]) -> std::io::Result<i32> {
    use super::projection::ParseError;

    let operation = match bindings::parse(args) {
        Ok(operation) => operation,
        Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
        Err(ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(ParseError::Io(error)) => return Err(error),
    };
    match operation {
        bindings::Operation::Api(request) => send_dispatch_request(with_caller_origin(*request)),
        bindings::Operation::Start(options) => launch::run(options),
        bindings::Operation::Open(options) => launch::open(options),
        bindings::Operation::Mcp => mcp::run(),
        bindings::Operation::Log(options) => print_audit_log(options),
    }
}

/// Without `--origin`, the calling pane is the sender.
fn with_caller_origin(mut request: Request) -> Request {
    if let Method::DispatchSend(params) = &mut request.method {
        if params.origin.is_none() {
            params.origin = caller_pane_id();
        }
    }
    request
}

fn caller_pane_id() -> Option<String> {
    std::env::var("HERDR_PANE_ID")
        .ok()
        .filter(|value| !value.is_empty())
}

fn send_dispatch_request(request: Request) -> std::io::Result<i32> {
    if let Some(response) = unsupported_response(&request.id)? {
        eprintln!(
            "{}",
            serde_json::to_string(&response).map_err(std::io::Error::other)?
        );
        return Ok(1);
    }
    super::print_response(&super::send_request(&request)?)
}

/// The error to report when the running server predates dispatch.
///
/// Connection failures return `None` so the request itself reports them the usual way.
fn unsupported_response(request_id: &str) -> std::io::Result<Option<ErrorResponse>> {
    let client = super::target::api_client()?;
    let Ok(status) = super::target::server_status(&client) else {
        return Ok(None);
    };
    if status
        .capabilities
        .as_ref()
        .is_some_and(|capabilities| capabilities.dispatch)
    {
        return Ok(None);
    }
    Ok(Some(ErrorResponse {
        id: request_id.to_owned(),
        error: ErrorBody {
            code: "dispatch_unsupported".into(),
            message: format!(
                "the running Herdr server ({}) does not support dispatch. {}",
                status.version.as_deref().unwrap_or("unknown version"),
                super::target::restart_guidance()
            ),
        },
    }))
}

fn print_audit_log(options: bindings::Log) -> std::io::Result<i32> {
    let limit = options.limit.unwrap_or(DEFAULT_LOG_LIMIT) as usize;
    let path = crate::dispatch::audit_log_path();
    for line in crate::dispatch::read_audit_tail(&path, limit)? {
        println!("{line}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::DispatchSendParams;

    fn send_request(origin: Option<&str>) -> Request {
        Request {
            id: "cli:dispatch:send".into(),
            method: Method::DispatchSend(DispatchSendParams {
                target: "reviewer".into(),
                text: "hello".into(),
                origin: origin.map(str::to_owned),
            }),
        }
    }

    #[test]
    fn explicit_origin_is_kept() {
        let request = with_caller_origin(send_request(Some("w9:p9")));
        let Method::DispatchSend(params) = request.method else {
            panic!("expected dispatch.send");
        };
        assert_eq!(params.origin.as_deref(), Some("w9:p9"));
    }

    #[test]
    fn missing_origin_comes_from_the_calling_pane() {
        let request = with_caller_origin(send_request(None));
        let Method::DispatchSend(params) = request.method else {
            panic!("expected dispatch.send");
        };
        assert_eq!(params.origin, caller_pane_id());
    }
}
