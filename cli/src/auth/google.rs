use super::callback::CallbackListener;
use crate::{
    config::{Config, GoogleConfig},
    error::{AuthError, WKCliError},
    loader::new_spinner,
    utils::compare_with_current_time,
};
use aion::*;
use chrono::{Duration, Utc};
use log::debug;
use openidconnect::{
    core::{
        CoreClient, CoreErrorResponseType, CoreProviderMetadata, CoreResponseType,
        CoreTokenResponse,
    },
    reqwest::async_http_client,
    AccessTokenHash, AuthenticationFlow, AuthorizationCode, ClientId, ClientSecret, CsrfToken,
    IssuerUrl, Nonce, OAuth2TokenResponse, PkceCodeChallenge, RedirectUrl, RefreshToken,
    RequestTokenError, Scope,
};

const EXPIRY_REMAINING_TIME_IN_MINS: i64 = 5;
const ISSUER_URL: &str = "https://accounts.google.com";
const HOSTED_DOMAIN: &str = "mindvalley.com";
const CALLBACK_PORT: u16 = 6758;

// Injected at compile time. Prod builds fail if the env vars are missing or
// empty; dev builds fall back to empty (set both locally to test the login).
//
// Google requires the secret of a desktop client when exchanging a code, but
// doesn't treat it as confidential, as it ships inside the application.
#[cfg(feature = "prod")]
const CLIENT_ID: &str = env!("GOOGLE_LOGIN_CLIENT_ID");
#[cfg(not(feature = "prod"))]
const CLIENT_ID: &str = match option_env!("GOOGLE_LOGIN_CLIENT_ID") {
    Some(client_id) => client_id,
    None => "",
};
#[cfg(feature = "prod")]
const CLIENT_SECRET: &str = env!("GOOGLE_LOGIN_CLIENT_SECRET");
#[cfg(not(feature = "prod"))]
const CLIENT_SECRET: &str = match option_env!("GOOGLE_LOGIN_CLIENT_SECRET") {
    Some(secret) => secret,
    None => "",
};

// A missing GitHub Actions secret expands to an empty string rather than an
// undefined env var, which env!() would happily accept.
#[cfg(feature = "prod")]
const _: () = assert!(
    !CLIENT_ID.is_empty(),
    "GOOGLE_LOGIN_CLIENT_ID must not be empty in prod builds"
);
#[cfg(feature = "prod")]
const _: () = assert!(
    !CLIENT_SECRET.is_empty(),
    "GOOGLE_LOGIN_CLIENT_SECRET must not be empty in prod builds"
);

pub fn need_tokens_refresh(config: &Config) -> Result<bool, WKCliError> {
    let google_config = config
        .auth
        .google
        .as_ref()
        .ok_or(WKCliError::UnAuthenticated)?;

    let remaining_duration = compare_with_current_time(&google_config.expiry_time);
    Ok(remaining_duration < EXPIRY_REMAINING_TIME_IN_MINS.minutes())
}

pub async fn login() -> Result<GoogleConfig, WKCliError> {
    let client = client().await?.set_redirect_uri(
        RedirectUrl::new(format!("http://127.0.0.1:{CALLBACK_PORT}"))
            .expect("Invalid redirect URL"),
    );

    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

    let (authorize_url, state, nonce) = client
        .authorize_url(
            AuthenticationFlow::<CoreResponseType>::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        )
        .add_scope(Scope::new("email".to_string()))
        .add_scope(Scope::new("profile".to_string()))
        .set_pkce_challenge(pkce_challenge)
        // Google only returns a refresh token for offline access, and after the
        // first login only when consent is asked for again.
        .add_extra_param("access_type", "offline")
        .add_extra_param("prompt", "consent")
        .add_extra_param("hd", HOSTED_DOMAIN)
        .url();

    let listener = CallbackListener::bind(CALLBACK_PORT)?;

    println!("Opening browser to:\n\n\t{authorize_url}\n");
    if webbrowser::open(authorize_url.as_str()).is_err() {
        println!("Unable to open the browser. Open the link above to continue.");
    }

    let spinner = new_spinner().with_message("Waiting for login");
    let code = listener.wait_for_code(state.secret());
    spinner.finish_and_clear();

    let token_response = client
        .exchange_code(AuthorizationCode::new(code?))
        .set_pkce_verifier(pkce_verifier)
        .request_async(async_http_client)
        .await
        .map_err(token_error)?;

    let id_token = token_response
        .extra_fields()
        .id_token()
        .ok_or_else(|| connect_error("Server did not return an ID token"))?;

    let claims = id_token
        .claims(&client.id_token_verifier(), &nonce)
        .map_err(|_err| connect_error("Failed to verify ID token"))?;

    // Verify the access token hash to ensure that the access token hasn't been substituted for
    // another user's.
    if let Some(expected_hash) = claims.access_token_hash() {
        let actual_hash = id_token
            .signing_alg()
            .ok()
            .and_then(|alg| AccessTokenHash::from_token(token_response.access_token(), &alg).ok());

        if actual_hash.as_ref() != Some(expected_hash) {
            return Err(connect_error("Invalid access token"));
        }
    }

    let refresh_token = token_response
        .refresh_token()
        .ok_or_else(|| connect_error("Server did not return a refresh token"))?;

    Ok(GoogleConfig {
        account: claims
            .email()
            .map(|email| email.to_string())
            .unwrap_or("<email not provided>".to_string()),
        subject: claims.subject().to_string(),
        id_token: id_token.to_string(),
        access_token: token_response.access_token().secret().to_owned(),
        expiry_time: expiry_time(&token_response)?,
        refresh_token: refresh_token.secret().to_owned(),
    })
}

pub async fn refresh_tokens(config: &Config) -> Result<GoogleConfig, WKCliError> {
    let google_config = config
        .auth
        .google
        .clone()
        .ok_or(WKCliError::UnAuthenticated)?;

    let token_response = client()
        .await?
        .exchange_refresh_token(&RefreshToken::new(google_config.refresh_token.clone()))
        .request_async(async_http_client)
        .await
        .map_err(token_error)?;

    apply_refresh(google_config, &token_response)
}

fn apply_refresh(
    google_config: GoogleConfig,
    token_response: &CoreTokenResponse,
) -> Result<GoogleConfig, WKCliError> {
    let id_token = token_response
        .extra_fields()
        .id_token()
        .ok_or_else(|| connect_error("Server did not return an ID token"))?;

    Ok(GoogleConfig {
        id_token: id_token.to_string(),
        access_token: token_response.access_token().secret().to_owned(),
        expiry_time: expiry_time(token_response)?,
        // Google keeps the same refresh token valid and leaves it out of the response.
        refresh_token: token_response
            .refresh_token()
            .map(|token| token.secret().to_owned())
            .unwrap_or(google_config.refresh_token),
        account: google_config.account,
        subject: google_config.subject,
    })
}

/// Whether the saved login can still be used to get new tokens.
pub async fn is_login_active(config: &Config) -> Result<bool, WKCliError> {
    match refresh_tokens(config).await {
        Ok(_) => Ok(true),
        Err(
            WKCliError::UnAuthenticated
            | WKCliError::AuthError(AuthError::RefreshTokenExpired { .. }),
        ) => Ok(false),
        Err(err) => Err(err),
    }
}

async fn client() -> Result<CoreClient, WKCliError> {
    let issuer_url = IssuerUrl::new(ISSUER_URL.to_string()).expect("Invalid issuer URL");

    let provider_metadata = CoreProviderMetadata::discover_async(issuer_url, async_http_client)
        .await
        .map_err(|_err| AuthError::OpenIDDiscoveryError)?;

    Ok(CoreClient::from_provider_metadata(
        provider_metadata,
        ClientId::new(CLIENT_ID.to_string()),
        Some(ClientSecret::new(CLIENT_SECRET.to_string())),
    ))
}

fn expiry_time(token_response: &CoreTokenResponse) -> Result<String, WKCliError> {
    let expires_in = token_response
        .expires_in()
        .and_then(|expires_in| Duration::from_std(expires_in).ok())
        .ok_or_else(|| connect_error("Server did not return access token expiration"))?;

    Ok((Utc::now() + expires_in).to_rfc3339())
}

fn token_error<RE: std::error::Error + 'static>(
    err: RequestTokenError<RE, openidconnect::StandardErrorResponse<CoreErrorResponseType>>,
) -> WKCliError {
    debug!("Token endpoint error: {:?}", err);

    match err {
        RequestTokenError::ServerResponse(error)
            if *error.error() == CoreErrorResponseType::InvalidGrant =>
        {
            AuthError::RefreshTokenExpired {
                message: error.to_string(),
            }
            .into()
        }
        RequestTokenError::ServerResponse(error) => connect_error(&error.to_string()),
        _ => connect_error("Failed to contact token endpoint"),
    }
}

fn connect_error(message: &str) -> WKCliError {
    AuthError::OpenIDConnectError {
        message: message.to_string(),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Only the shape matters here, as nothing in these tests verifies the signature.
    const ID_TOKEN: &str = "eyJhbGciOiJSUzI1NiJ9.eyJpc3MiOiJodHRwczovL2FjY291bnRzLmdvb2dsZS5jb20iLCJhdWQiOiJjIiwiZXhwIjoxLCJpYXQiOjEsInN1YiI6IjEifQ.c2ln";

    fn saved_login() -> GoogleConfig {
        GoogleConfig {
            account: "test@example.com".to_string(),
            subject: "subject".to_string(),
            id_token: "old_id_token".to_string(),
            access_token: "old_access_token".to_string(),
            expiry_time: "2020-01-01T00:00:00+00:00".to_string(),
            refresh_token: "saved_refresh_token".to_string(),
        }
    }

    #[test]
    fn test_refresh_keeps_the_saved_refresh_token() {
        let response: CoreTokenResponse = serde_json::from_str(&format!(
            r#"{{"access_token":"new_access_token","expires_in":3599,"token_type":"Bearer","id_token":"{ID_TOKEN}"}}"#
        ))
        .unwrap();

        let refreshed = apply_refresh(saved_login(), &response).unwrap();

        assert_eq!(refreshed.refresh_token, "saved_refresh_token");
        assert_eq!(refreshed.access_token, "new_access_token");
        assert_eq!(refreshed.id_token, ID_TOKEN);
        assert_eq!(refreshed.account, "test@example.com");
        assert!(compare_with_current_time(&refreshed.expiry_time) > 55.minutes());
    }

    #[test]
    fn test_refresh_fails_without_an_id_token() {
        let response: CoreTokenResponse = serde_json::from_str(
            r#"{"access_token":"new_access_token","expires_in":3599,"token_type":"Bearer"}"#,
        )
        .unwrap();

        assert!(apply_refresh(saved_login(), &response).is_err());
    }
}
