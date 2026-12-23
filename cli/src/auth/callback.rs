use crate::error::{AuthError, WKCliError};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
};
use url::Url;

const SUCCESS_MESSAGE: &str = "You are now authenticated with the wukong CLI! The authentication flow has completed successfully. You can close this window and go back to your terminal :)";
const FAILURE_MESSAGE: &str =
    "The login did not complete. You can close this window and go back to your terminal.";

/// Receives the browser redirect at the end of a login.
///
/// Bind it before opening the browser, so that the redirect can't arrive first.
pub struct CallbackListener(TcpListener);

impl CallbackListener {
    pub fn bind(port: u16) -> Result<Self, WKCliError> {
        TcpListener::bind(("127.0.0.1", port))
            .map(Self)
            .map_err(|err| {
                AuthError::LoginFailed {
                    message: format!("Unable to listen on port {port} for the login: {err}"),
                }
                .into()
            })
    }

    /// Waits for the redirect and returns its authorization code.
    ///
    /// Browsers also make requests of their own, such as for a favicon. Those
    /// carry neither a code nor an error and are skipped.
    pub fn wait_for_code(self, expected_state: &str) -> Result<String, WKCliError> {
        loop {
            let (mut stream, _) = self.0.accept()?;

            let mut request_line = String::new();
            BufReader::new(&stream).read_line(&mut request_line)?;

            let Some(result) = parse_callback(&request_line, expected_state) else {
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n");
                continue;
            };

            let message = if result.is_ok() {
                SUCCESS_MESSAGE
            } else {
                FAILURE_MESSAGE
            };
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\n\r\n{}",
                    message.len(),
                    message
                )
                .as_bytes(),
            );

            return result.map_err(|message| AuthError::LoginFailed { message }.into());
        }
    }
}

fn parse_callback(request_line: &str, expected_state: &str) -> Option<Result<String, String>> {
    let path = request_line.split_whitespace().nth(1)?;
    let url = Url::parse("http://localhost").ok()?.join(path).ok()?;
    let mut params: HashMap<String, String> = url.query_pairs().into_owned().collect();

    if let Some(error) = params.remove("error") {
        return Some(Err(params.remove("error_description").unwrap_or(error)));
    }

    let code = params.remove("code")?;
    if params.get("state").map(String::as_str) != Some(expected_state) {
        return Some(Err("The login response doesn't match this login.".into()));
    }

    Some(Ok(code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_callback_returns_the_code() {
        assert_eq!(
            parse_callback("GET /?state=abc&code=4%2F0A HTTP/1.1\r\n", "abc"),
            Some(Ok("4/0A".to_string()))
        );
    }

    #[test]
    fn test_parse_callback_rejects_another_state() {
        assert!(matches!(
            parse_callback("GET /?state=other&code=123 HTTP/1.1\r\n", "abc"),
            Some(Err(_))
        ));
        assert!(matches!(
            parse_callback("GET /?code=123 HTTP/1.1\r\n", "abc"),
            Some(Err(_))
        ));
    }

    #[test]
    fn test_parse_callback_returns_the_provider_error() {
        assert_eq!(
            parse_callback("GET /?error=access_denied&state=abc HTTP/1.1\r\n", "abc"),
            Some(Err("access_denied".to_string()))
        );
    }

    #[test]
    fn test_parse_callback_skips_other_requests() {
        assert_eq!(parse_callback("GET /favicon.ico HTTP/1.1\r\n", "abc"), None);
        assert_eq!(parse_callback("", "abc"), None);
    }
}
