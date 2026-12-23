use aion::*;
use chrono::{DateTime, Duration, Local};
use log::debug;
use once_cell::sync::Lazy;
use openidconnect::CsrfToken;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use url::Url;

use super::callback::CallbackListener;
use crate::{
    config::{Config, VaultConfig},
    error::{AuthError, WKCliError},
    loader::new_spinner,
    output::colored_println,
    utils::compare_with_current_time,
};

#[derive(Debug, Serialize, Deserialize)]
pub struct Auth {
    pub client_token: String,
    pub lease_duration: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Renew {
    pub auth: Auth,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Login {
    pub auth: Auth,
}

#[derive(Debug, Deserialize)]
struct AuthUrlResponse {
    data: AuthUrlData,
}

#[derive(Debug, Deserialize)]
struct AuthUrlData {
    auth_url: String,
}

const AUTH_URL_URL: &str = "/v1/auth/oidc/oidc/auth_url";
const CALLBACK_URL: &str = "/v1/auth/oidc/oidc/callback";
const CALLBACK_PORT: u16 = 8250;
const RENEW_TOKEN_URL: &str = "/v1/auth/token/renew-self";
const VERIFY_TOKEN_URL: &str = "/v1/auth/token/lookup-self";

pub static BASE_URL: Lazy<String> = Lazy::new(|| {
    #[cfg(feature = "prod")]
    return "https://bunker.mindvalley.dev:8200".to_string();

    #[cfg(not(feature = "prod"))]
    {
        match std::env::var("WUKONG_DEV_VAULT_API_URL") {
            Ok(vault_api_url) => vault_api_url,
            Err(_) => "https://bunker.mindvalley.dev:8200".to_string(),
        }
    }
});

pub async fn get_token_or_login(config: &mut Config) -> Result<String, WKCliError> {
    let client = reqwest::Client::new();

    if let Some(vault_config) = config.auth.vault.clone() {
        match verify_token(&client, &BASE_URL, &vault_config.api_token).await {
            Ok(_) => {
                let remaining_duration = compare_with_current_time(&vault_config.expiry_time);
                if remaining_duration < 1.hours() {
                    debug!("Extending the token expiration time");
                    let loader = new_spinner();
                    loader.set_message("Renewing the token...");

                    let renew_token_resp =
                        renew_token(&client, &BASE_URL, &vault_config.api_token).await?;

                    save_token(config, &vault_config.api_token, renew_token_resp.auth)?;
                    loader.finish_and_clear();
                }

                return Ok(vault_config.api_token);
            }
            Err(WKCliError::AuthError(AuthError::VaultPermissionDenied)) => {}
            Err(err) => return Err(err),
        }
    }

    colored_println!("Login to Bunker with your Google account");

    let auth = login(&client, &BASE_URL).await?.auth;
    let token = auth.client_token.clone();
    save_token(config, &token, auth)?;

    colored_println!("You are now logged in to Bunker.\n");
    Ok(token)
}

fn save_token(config: &mut Config, token: &str, auth: Auth) -> Result<(), WKCliError> {
    config.auth.vault = Some(VaultConfig {
        api_token: token.to_string(),
        expiry_time: calculate_expiry_time(auth.lease_duration),
    });
    config.save_to_default_path()?;

    Ok(())
}

async fn login(client: &reqwest::Client, base_url: &str) -> Result<Login, WKCliError> {
    // Ties the login to this process: Vault only accepts the code with the same nonce.
    let client_nonce = CsrfToken::new_random().secret().to_owned();
    let auth_url = fetch_auth_url(client, base_url, &client_nonce).await?;
    let state = state_from_auth_url(&auth_url)?;

    let listener = CallbackListener::bind(CALLBACK_PORT)?;

    println!("Opening browser to:\n\n\t{auth_url}\n");
    if webbrowser::open(&auth_url).is_err() {
        println!("Unable to open the browser. Open the link above to continue.");
    }

    let loader = new_spinner();
    loader.set_message("Waiting for login");
    let code = listener.wait_for_code(&state);
    loader.finish_and_clear();

    exchange_code(client, base_url, &state, &code?, &client_nonce).await
}

async fn fetch_auth_url(
    client: &reqwest::Client,
    base_url: &str,
    client_nonce: &str,
) -> Result<String, WKCliError> {
    let response = client
        .post(format!("{}{}", base_url, AUTH_URL_URL))
        .json(&serde_json::json!({
            "redirect_uri": format!("http://localhost:{CALLBACK_PORT}/oidc/callback"),
            "client_nonce": client_nonce,
        }))
        .send()
        .await?;

    if !response.status().is_success() {
        let status = response.status();
        let message = response.text().await?;

        return Err(handle_error(status, message).await);
    }

    Ok(response.json::<AuthUrlResponse>().await?.data.auth_url)
}

fn state_from_auth_url(auth_url: &str) -> Result<String, WKCliError> {
    // Vault answers with an empty URL when it doesn't allow the redirect.
    Url::parse(auth_url)
        .ok()
        .and_then(|url| {
            url.query_pairs()
                .find(|(key, _)| key == "state")
                .map(|(_, state)| state.into_owned())
        })
        .ok_or_else(|| {
            AuthError::LoginFailed {
                message: "Vault did not return a login URL.".to_string(),
            }
            .into()
        })
}

async fn exchange_code(
    client: &reqwest::Client,
    base_url: &str,
    state: &str,
    code: &str,
    client_nonce: &str,
) -> Result<Login, WKCliError> {
    let response = client
        .get(format!("{}{}", base_url, CALLBACK_URL))
        .query(&[
            ("state", state),
            ("code", code),
            ("client_nonce", client_nonce),
        ])
        .send()
        .await?;

    if !response.status().is_success() {
        let status = response.status();
        let message = response.text().await?;

        return Err(handle_error(status, message).await);
    }

    response.json::<Login>().await.map_err(|err| err.into())
}

async fn verify_token(
    client: &reqwest::Client,
    base_url: &str,
    api_token: &str,
) -> Result<bool, WKCliError> {
    debug!("Verifying token ...");
    let url = format!("{}{}", base_url, VERIFY_TOKEN_URL);
    let loader = new_spinner();
    loader.set_message("Verifying the token...");

    let response = client
        .get(url)
        .header("X-Vault-Token", api_token)
        .send()
        .await?;

    loader.finish_and_clear();

    debug!("verify token: {:?}", response);

    if !response.status().is_success() {
        let status = response.status();
        let message = response.text().await?;

        return Err(handle_error(status, message).await);
    }

    Ok(true)
}

async fn renew_token(
    client: &reqwest::Client,
    base_url: &str,
    api_token: &str,
) -> Result<Renew, WKCliError> {
    debug!("Renewing token ...");
    let url = format!("{}{}", base_url, RENEW_TOKEN_URL);

    let response = client
        .post(url)
        .header("X-Vault-Token", api_token)
        .form(&[("increment", "24h")])
        .send()
        .await?;

    debug!("renew token: {:?}", response);

    if !response.status().is_success() {
        let status = response.status();
        let message = response.text().await?;

        return Err(handle_error(status, message).await);
    }

    response.json::<Renew>().await.map_err(|err| err.into())
}

fn calculate_expiry_time(lease_duration: i64) -> String {
    let current_time: DateTime<Local> = Local::now();
    let expiry_time = current_time + Duration::try_seconds(lease_duration).unwrap();

    expiry_time.to_rfc3339()
}

async fn handle_error(status: StatusCode, message: String) -> WKCliError {
    debug!("Vault Auth Error: status {status:?}, message: {message:?}");

    match status {
        StatusCode::NOT_FOUND => AuthError::VaultSecretNotFound.into(),
        StatusCode::FORBIDDEN => AuthError::VaultPermissionDenied.into(),
        _ => AuthError::VaultResponseError {
            code: status.to_string(),
            message,
        }
        .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;

    #[tokio::test]
    async fn test_fetch_auth_url() {
        let server = MockServer::start();

        let mock_server = server.mock(|when, then| {
            when.method(POST)
                .path(AUTH_URL_URL)
                .json_body(serde_json::json!({
                    "redirect_uri": "http://localhost:8250/oidc/callback",
                    "client_nonce": "test_nonce",
                }));
            then.status(200)
                .header("content-type", "application/json; charset=UTF-8")
                .body(r#"{"data": {"auth_url": "https://example.com/auth?state=st_123"}}"#);
        });

        let client = reqwest::Client::new();
        let auth_url = fetch_auth_url(&client, &server.base_url(), "test_nonce")
            .await
            .unwrap();

        mock_server.assert();
        assert_eq!(state_from_auth_url(&auth_url).unwrap(), "st_123");
    }

    #[test]
    fn test_state_from_auth_url_when_redirect_is_not_allowed() {
        assert!(matches!(
            state_from_auth_url("").unwrap_err(),
            WKCliError::AuthError(AuthError::LoginFailed { .. })
        ));
    }

    #[tokio::test]
    async fn test_exchange_code() {
        let server = MockServer::start();

        let mock_server = server.mock(|when, then| {
            when.method(GET)
                .path(CALLBACK_URL)
                .query_param("state", "st_123")
                .query_param("code", "4/0A")
                .query_param("client_nonce", "test_nonce");
            then.status(200)
                .header("content-type", "application/json; charset=UTF-8")
                .body(r#"{"auth": {"client_token": "test_token", "lease_duration": 3600}}"#);
        });

        let client = reqwest::Client::new();
        let login = exchange_code(&client, &server.base_url(), "st_123", "4/0A", "test_nonce")
            .await
            .unwrap();

        mock_server.assert();
        assert_eq!(login.auth.client_token, "test_token");
    }

    #[tokio::test]
    async fn test_exchange_code_when_login_is_rejected() {
        let server = MockServer::start();

        server.mock(|when, then| {
            when.method(GET).path(CALLBACK_URL);
            then.status(400)
                .header("content-type", "application/json; charset=UTF-8")
                .body(r#"{"errors": ["error validating claims"]}"#);
        });

        let client = reqwest::Client::new();
        let error = exchange_code(&client, &server.base_url(), "st_123", "4/0A", "test_nonce")
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            WKCliError::AuthError(AuthError::VaultResponseError { .. })
        ));
    }

    #[tokio::test]
    async fn test_verify_token() {
        let server = MockServer::start();

        let api_token = "secret_token";

        let api_resp = r#"
            {
              "data": {
                "expire_time": "2019-12-10T10:10:10.000000Z",
                "issue_time": "2019-10-10T10:10:10.000000Z"
                }
            }"#;

        let mock_server = server.mock(|when, then| {
            when.method(GET)
                .path_contains(VERIFY_TOKEN_URL)
                .header("X-Vault-Token", api_token);
            then.status(200)
                .header("content-type", "application/json; charset=UTF-8")
                .body(api_resp);
        });

        let client = reqwest::Client::new();
        let response = verify_token(&client, &server.base_url(), api_token).await;

        mock_server.assert();
        assert!(response.is_ok());

        assert!(response.unwrap());
    }

    #[tokio::test]
    async fn test_renew_token() {
        let server = MockServer::start();

        let api_token = "test_token";
        let api_resp = r#"
            {
              "auth": {
                "client_token": "test_token",
                "lease_duration": 0
                }
            }"#;

        let mock_server = server.mock(|when, then| {
            when.method(POST)
                .path_contains(RENEW_TOKEN_URL)
                .body(format!("increment={}", "24h"))
                .header("X-Vault-Token", api_token);
            then.status(200)
                .header("content-type", "application/json; charset=UTF-8")
                .body(api_resp);
        });

        let client = reqwest::Client::new();
        let response = renew_token(&client, &server.base_url(), api_token).await;

        mock_server.assert();
        assert!(response.is_ok());

        let renew_data = response.unwrap();
        assert_eq!(renew_data.auth.client_token, "test_token");
        assert_eq!(renew_data.auth.lease_duration, 0);
    }
}
