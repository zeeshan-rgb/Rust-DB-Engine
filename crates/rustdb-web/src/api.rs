//! The REST API: requests in, sessions of the server used, JSON out
//! (docs/phase12/TOOLS_DESIGN.md §3).

use std::net::IpAddr;
use std::sync::{Arc, TryLockError};

use rustdb_catalog::{vector_text, Row, Value};
use rustdb_common::json::{write_real, write_text, Json};
use rustdb_common::Error;
use rustdb_execution::StatementResult;
use rustdb_protocol::Login;

use crate::http::{Request, Response};
use crate::sessions::Session;
use crate::Shared;

/// Beyond this, a program that keeps numbers as 64-bit floats (JavaScript) loses digits.
const EXACT: u64 = 1 << 53;

fn failure(status: u16, kind: &str, message: &str) -> Response {
    let mut body = String::new();
    put_error(&mut body, kind, message);
    Response::json(status, format!("{{{body}}}"))
}

pub(crate) fn refuse(status: u16, why: &str) -> Response {
    failure(status, "request", why)
}

fn put_error(out: &mut String, kind: &str, message: &str) {
    out.push_str("\"error\":{\"kind\":");
    write_text(out, kind);
    out.push_str(",\"message\":");
    write_text(out, message);
    out.push('}');
}

fn status_of(e: &Error) -> u16 {
    match e {
        Error::InvalidInput(_) | Error::Syntax(_) | Error::NotImplemented(_) => 400,
        Error::Denied(_) => 403,
        Error::Constraint(_) => 409,
        Error::Disconnected(_) => 410,
        Error::Busy(_) | Error::Locked(_) => 503,
        Error::Stopped(_) => 504,
        Error::Io(_) | Error::Corrupt(_) => 500,
    }
}

/// Whether `host` (of the Host header) means this computer.
fn is_here(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    let ip = name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    ip || name.eq_ignore_ascii_case("localhost")
}

/// Refuses requests that a page from elsewhere made the browser send. Needs no body.
pub(crate) fn check(shared: &Shared, request: &Request) -> std::result::Result<(), Response> {
    let host = request.header("host").unwrap_or("");
    if shared.here_only && !is_here(host) {
        // A page whose name was pointed at 127.0.0.1 is not of this computer.
        return Err(refuse(
            403,
            "this server is for this computer only: use 127.0.0.1",
        ));
    }
    if let Some(origin) = request.header("origin") {
        let scheme = if shared.encrypted { "https" } else { "http" };
        if !origin.eq_ignore_ascii_case(&format!("{scheme}://{host}")) {
            return Err(refuse(
                403,
                "requests from other web pages are not answered",
            ));
        }
    }
    if request.method == "POST" {
        let kind = request.header("content-type").unwrap_or("");
        let kind = kind.split(';').next().unwrap_or("").trim();
        if !kind.eq_ignore_ascii_case("application/json") {
            return Err(refuse(415, "send Content-Type: application/json"));
        }
    }
    Ok(())
}

fn bearer(request: &Request) -> Option<&str> {
    let given = request.header("authorization")?;
    let (scheme, token) = given.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// The session whose token the request holds.
pub(crate) fn session_of(shared: &Shared, request: &Request) -> Option<Arc<Session>> {
    bearer(request).and_then(|token| shared.sessions.get(token))
}

fn unknown_session() -> Response {
    failure(401, "session", "the session has ended: log in again")
}

fn cannot_log_in(e: &Error) -> Response {
    let status = match e {
        Error::Denied(_) => 401,
        // The server is full, or stopping.
        Error::Disconnected(_) => 503,
        e => status_of(e),
    };
    failure(status, e.kind(), &e.to_string())
}

pub(crate) fn answer(
    shared: &Shared,
    request: &Request,
    body: &[u8],
    from: std::net::SocketAddr,
) -> Response {
    let method = request.method.as_str();
    let what = request.path.strip_prefix("/api/v1/").unwrap_or("");
    let allowed = match what {
        "status" => "GET",
        "query" | "cancel" => "POST",
        "sessions" if method == "DELETE" => "DELETE",
        "sessions" => "POST",
        _ => return refuse(404, "there is nothing here: see docs/phase12/WEB_GUIDE.md"),
    };
    if method != allowed {
        return refuse(405, &format!("use {allowed}"));
    }
    match (what, method) {
        ("status", _) => {
            let mut out = String::from("{\"server\":\"RustDB\",\"version\":");
            write_text(&mut out, rustdb_common::VERSION);
            out.push_str(",\"database\":");
            write_text(&mut out, &shared.connector.database());
            let login = shared.connector.has_users();
            out.push_str(&format!(",\"login\":{login}}}"));
            Response::json(200, out)
        }
        ("sessions", "DELETE") => match bearer(request).map(|t| shared.sessions.end(t)) {
            Some(true) => Response::empty(),
            _ => unknown_session(),
        },
        ("cancel", _) => match session_of(shared, request) {
            Some(session) => {
                session.cancel();
                Response::empty()
            }
            None => unknown_session(),
        },
        _ => {
            let body = std::str::from_utf8(body).map_err(|_| "the body is not UTF-8".into());
            let body = match body.and_then(Json::parse) {
                Ok(body @ Json::Object(_)) => body,
                Ok(_) => return refuse(400, "the body must be a JSON object"),
                Err(e) => return refuse(400, &format!("the body is not JSON: {e}")),
            };
            let result = if what == "sessions" {
                start_session(shared, &body, from)
            } else {
                query(shared, request, &body, from)
            };
            result.unwrap_or_else(|response| response)
        }
    }
}

/// The text of an optional key.
fn text(body: &Json, key: &str) -> std::result::Result<Option<String>, Response> {
    match body.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(_) => Err(refuse(400, &format!("{key} must be a text"))),
    }
}

type Answer = std::result::Result<Response, Response>;

fn start_session(shared: &Shared, body: &Json, from: std::net::SocketAddr) -> Answer {
    let login = Login {
        user: text(body, "user")?.unwrap_or_default(),
        password: text(body, "password")?,
        trust: None,
    };
    let client = shared.connector.connect(from, &login);
    let client = client.map_err(|e| cannot_log_in(&e))?;
    let mut out = String::from("{\"database\":");
    write_text(&mut out, client.database());
    let (token, _) = shared.sessions.add(client).map_err(|e| cannot_log_in(&e))?;
    let seconds = shared.sessions.idle.as_secs();
    out.push_str(&format!(",\"expires_seconds\":{seconds},\"token\":"));
    write_text(&mut out, &token);
    out.push('}');
    Ok(Response::json(201, out))
}

/// `Authorization: Basic`, or no login at all.
fn login_of(request: &Request) -> std::result::Result<Login, Response> {
    let Some(given) = request.header("authorization") else {
        return Ok(Login::default());
    };
    let wrong = || refuse(400, "Authorization must be Bearer TOKEN or Basic");
    let (scheme, code) = given.split_once(' ').ok_or_else(wrong)?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return Err(wrong());
    }
    let bytes = from_base64(code.trim()).ok_or_else(wrong)?;
    let pair = String::from_utf8(bytes).map_err(|_| wrong())?;
    let (user, password) = pair.split_once(':').ok_or_else(wrong)?;
    Ok(Login {
        user: user.into(),
        password: Some(password.into()),
        trust: None,
    })
}

fn from_base64(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut bits, mut count) = (0u32, 0);
    for b in text.bytes() {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    (count < 6).then_some(out)
}

/// A value for a `?`.
fn value(json: &Json) -> std::result::Result<Value, Response> {
    Ok(match json {
        Json::Null => Value::Null,
        Json::Boolean(b) => Value::Boolean(*b),
        Json::Integer(i) => Value::Integer(*i),
        Json::Text(t) => Value::Text(t.clone()),
        Json::Real(r) => Value::real(*r).map_err(|e| refuse(400, &e.to_string()))?,
        // A list of numbers is a VECTOR where one is needed.
        Json::Array(_) | Json::Object(_) => Value::Json(json.to_string()),
    })
}

struct Shape {
    max_rows: usize,
    big_integers_as_text: bool,
}

fn query(shared: &Shared, request: &Request, body: &Json, from: std::net::SocketAddr) -> Answer {
    let sql = text(body, "sql")?.ok_or_else(|| refuse(400, "sql is missing"))?;
    let values: Row = match body.get("values") {
        None | Some(Json::Null) => Row::new(),
        Some(Json::Array(values)) => values
            .iter()
            .map(value)
            .collect::<std::result::Result<_, _>>()?,
        Some(_) => return Err(refuse(400, "values must be a list")),
    };
    let shape = Shape {
        max_rows: match body.get("max_rows") {
            None | Some(Json::Null) => usize::MAX,
            Some(Json::Integer(n)) if *n >= 0 => *n as usize,
            Some(_) => return Err(refuse(400, "max_rows must be a whole number from 0")),
        },
        big_integers_as_text: match body.get("big_integers_as_text") {
            None | Some(Json::Null) => false,
            Some(Json::Boolean(b)) => *b,
            Some(_) => return Err(refuse(400, "big_integers_as_text must be true or false")),
        },
    };
    if bearer(request).is_some() {
        let session = session_of(shared, request).ok_or_else(unknown_session)?;
        return Ok(run(shared, &session, &sql, &values, &shape));
    }
    let client = shared.connector.connect(from, &login_of(request)?);
    let client = client.map_err(|e| cannot_log_in(&e))?;
    // Known like the others while it runs, so that stopping the gateway reaches it.
    let (token, session) = shared.sessions.add(client).map_err(|e| cannot_log_in(&e))?;
    let response = run(shared, &session, &sql, &values, &shape);
    shared.sessions.end(&token);
    Ok(response)
}

fn run(shared: &Shared, session: &Session, sql: &str, values: &[Value], shape: &Shape) -> Response {
    let mut client = match session.client.try_lock() {
        Ok(client) => client,
        Err(TryLockError::WouldBlock) => {
            return failure(409, "session", "this session is still running a statement")
        }
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
    };
    let mut out = String::from("{\"results\":[");
    let mut failed = None;
    let mut first = true;
    let ended = client.execute_each(sql, values, |result| match result {
        Ok(result) => {
            if !std::mem::take(&mut first) {
                out.push(',');
            }
            put_result(&mut out, &result, shape);
        }
        Err(e) => failed = Some(e),
    });
    out.push(']');
    if let Err(e) = ended {
        shared.sessions.forget(session);
        failed = Some(e);
    }
    session.touch();
    let mut status = 200;
    if let Some(e) = failed {
        status = status_of(&e);
        out.push(',');
        put_error(&mut out, e.kind(), &e.to_string());
    }
    out.push_str(&format!(
        ",\"in_transaction\":{}}}",
        client.in_transaction()
    ));
    Response::json(status, out)
}

fn put_result(out: &mut String, result: &StatementResult, shape: &Shape) {
    let mut one = |key: &str, text: &str| {
        out.push_str(&format!("{{\"{key}\":"));
        write_text(out, text);
        out.push('}');
    };
    match result {
        StatementResult::Done { message } => one("message", message),
        StatementResult::Explain { plan } => one("plan", plan),
        StatementResult::Affected { count } => out.push_str(&format!("{{\"affected\":{count}}}")),
        StatementResult::Rows { columns, rows } => {
            out.push_str("{\"columns\":[");
            for (i, name) in columns.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_text(out, name);
            }
            out.push_str("],\"rows\":[");
            for (i, row) in rows.iter().take(shape.max_rows).enumerate() {
                out.push_str(if i > 0 { ",[" } else { "[" });
                for (i, value) in row.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    put_value(out, value, shape);
                }
                out.push(']');
            }
            out.push(']');
            if rows.len() > shape.max_rows {
                out.push_str(&format!(
                    ",\"rows_left_out\":{}",
                    rows.len() - shape.max_rows
                ));
            }
            out.push('}');
        }
    }
}

fn put_value(out: &mut String, value: &Value, shape: &Shape) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Integer(i) if shape.big_integers_as_text && i.unsigned_abs() > EXACT => {
            out.push_str(&format!("\"{i}\""))
        }
        Value::Integer(i) => out.push_str(&i.to_string()),
        Value::Text(text) => write_text(out, text),
        Value::Real(r) => write_real(out, *r),
        // The numbers in it can be too large for JavaScript, too.
        Value::Json(json) if shape.big_integers_as_text => write_text(out, json),
        Value::Json(json) => out.push_str(json),
        Value::Vector(v) => out.push_str(&vector_text(v)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64() {
        for (code, text) in [
            ("", ""),
            ("YQ==", "a"),
            ("YW5uOnB3", "ann:pw"),
            ("w6k", "é"),
        ] {
            assert_eq!(from_base64(code).unwrap(), text.as_bytes(), "{code}");
        }
        assert!(from_base64("a").is_none() && from_base64("a b=").is_none());
    }

    #[test]
    fn which_hosts_are_here() {
        for host in [
            "127.0.0.1:80",
            "localhost",
            "LOCALHOST:1",
            "[::1]:80",
            "127.9.9.9",
        ] {
            assert!(is_here(host), "{host}");
        }
        for host in [
            "",
            "evil.example:80",
            "127.0.0.1.evil.example",
            "localhost.evil",
            "[::2]",
            "10.0.0.1",
        ] {
            assert!(!is_here(host), "{host}");
        }
    }
}
