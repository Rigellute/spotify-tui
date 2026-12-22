use chrono::DateTime;
use rspotify::{
  clients::{BaseClient, OAuthClient},
  http::HttpError,
  AuthCodeSpotify, ClientError, ClientResult, Token,
};
use serde_json::Value;
use std::{fs, io};

fn parse_cached_token(contents: &str) -> Option<Token> {
  let mut token: Value = serde_json::from_str(contents).ok()?;
  // rspotify 0.10 cached `expires_at` as a unix timestamp, while newer versions only read RFC 3339
  // dates. Convert it so that caches written by older releases keep working.
  if let Some(timestamp) = token["expires_at"].as_i64() {
    token["expires_at"] = DateTime::from_timestamp(timestamp, 0)
      .map(|expires_at| expires_at.to_rfc3339())
      .into();
  }
  serde_json::from_value(token).ok()
}

/// Load the cached token into the client, refreshing it first if it has expired.
/// Returns `None` if the user has to authorize the app again.
pub async fn get_cached_token(spotify: &AuthCodeSpotify) -> ClientResult<Option<Token>> {
  let cached_token = fs::read_to_string(&spotify.get_config().cache_path)
    .ok()
    .and_then(|contents| parse_cached_token(&contents));
  let token = match cached_token {
    Some(token) if spotify.get_oauth().scopes.is_subset(&token.scopes) => token,
    _ => return Ok(None),
  };

  let is_expired = token.is_expired();
  *spotify.get_token().lock().await.unwrap() = Some(token);
  if is_expired {
    // This also updates the cache
    match spotify.refresh_token().await {
      Ok(()) => (),
      Err(ClientError::InvalidToken) => return Ok(None),
      Err(ClientError::Http(e)) if matches!(*e, HttpError::StatusCode(_)) => return Ok(None),
      // For example a network error, which doesn't mean that the token was rejected
      Err(e) => return Err(e),
    }
  }

  Ok(current_token(spotify).await)
}

/// Open the authorization page in the browser
pub fn request_token(spotify: &AuthCodeSpotify) {
  let auth_url = match spotify.get_authorize_url(false) {
    Ok(auth_url) => auth_url,
    Err(e) => {
      eprintln!("Error {:?}", e);
      return;
    }
  };
  match webbrowser::open(&auth_url) {
    Ok(_) => println!("Opened {} in your browser", auth_url),
    Err(why) => eprintln!("Error {:?};Please navigate here [{:?}] ", why, auth_url),
  }
}

/// Exchange the code in the redirect url for a token, which is then cached
pub async fn process_token(spotify: &AuthCodeSpotify, url: &str) -> Option<Token> {
  let code = spotify.parse_response_code(url)?;
  spotify.request_token(&code).await.ok()?;
  current_token(spotify).await
}

/// Get the token from the cache, or ask the user to authorize the app again
pub async fn get_token(spotify: &AuthCodeSpotify) -> ClientResult<Option<Token>> {
  match get_cached_token(spotify).await? {
    Some(token) => Ok(Some(token)),
    None => {
      request_token(spotify);
      println!("Enter the URL you were redirected to: ");
      let mut input = String::new();
      match io::stdin().read_line(&mut input) {
        Ok(_) => Ok(process_token(spotify, &input).await),
        Err(_) => Ok(None),
      }
    }
  }
}

async fn current_token(spotify: &AuthCodeSpotify) -> Option<Token> {
  spotify.get_token().lock().await.unwrap().clone()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::mock_api;
  use serde_json::json;
  use std::path::PathBuf;

  // The format written by rspotify 0.10
  fn old_cache(expires_at: i64) -> String {
    json!({
      "access_token": "old-access",
      "token_type": "Bearer",
      "expires_in": 3600,
      "expires_at": expires_at,
      "refresh_token": "old-refresh",
      "scope": "user-library-read user-read-private"
    })
    .to_string()
  }

  fn cache_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("spt-test-{}-{}.json", std::process::id(), name))
  }

  fn new_token_response() -> String {
    json!({
      "access_token": "new-access",
      "token_type": "Bearer",
      "expires_in": 3600,
      "scope": "user-library-read"
    })
    .to_string()
  }

  #[test]
  fn reads_old_cache_format() {
    let token = parse_cached_token(&old_cache(1_629_800_000)).unwrap();
    assert_eq!(token.access_token, "old-access");
    assert_eq!(token.refresh_token.as_deref(), Some("old-refresh"));
    assert_eq!(token.expires_at.unwrap().timestamp(), 1_629_800_000);
    assert_eq!(token.scopes.len(), 2);
    assert!(token.is_expired());
  }

  #[test]
  fn reads_new_cache_format() {
    let token = parse_cached_token(&old_cache(1_629_800_000)).unwrap();
    let contents = serde_json::to_string(&token).unwrap();
    assert_eq!(parse_cached_token(&contents), Some(token));
  }

  #[test]
  fn ignores_invalid_cache() {
    assert_eq!(parse_cached_token(""), None);
    assert_eq!(parse_cached_token("[]"), None);
    assert_eq!(parse_cached_token("{}"), None);
  }

  #[tokio::test]
  async fn uses_old_cache_without_requests() {
    let path = cache_path("valid");
    fs::write(&path, old_cache(4_000_000_000)).unwrap();
    // Nothing listens on this address
    let spotify = mock_api::client("http://127.0.0.1:1/", path.clone());

    let token = get_cached_token(&spotify).await.unwrap().unwrap();
    fs::remove_file(&path).unwrap();
    assert_eq!(token.access_token, "old-access");
  }

  #[tokio::test]
  async fn refreshes_expired_old_cache() {
    let path = cache_path("expired");
    fs::write(&path, old_cache(1_629_800_000)).unwrap();
    let (url, server) = mock_api::serve(1, |_| ("200 OK", new_token_response()));
    let spotify = mock_api::client(&url, path.clone());

    let token = get_cached_token(&spotify).await.unwrap().unwrap();
    let cached_token = parse_cached_token(&fs::read_to_string(&path).unwrap()).unwrap();
    fs::remove_file(&path).unwrap();

    assert_eq!(token.access_token, "new-access");
    assert_eq!(token.refresh_token.as_deref(), Some("old-refresh"));
    assert!(!token.is_expired());
    assert_eq!(cached_token, token);

    let request = &server.join().unwrap()[0];
    assert!(request.starts_with("POST /api/token\n"));
    assert!(request.contains("grant_type=refresh_token"));
    assert!(request.contains("refresh_token=old-refresh"));
  }

  #[tokio::test]
  async fn asks_again_when_refresh_is_rejected() {
    let path = cache_path("rejected");
    fs::write(&path, old_cache(1_629_800_000)).unwrap();
    let (url, _server) = mock_api::serve(1, |_| ("400 Bad Request", String::new()));
    let spotify = mock_api::client(&url, path.clone());

    let token = get_cached_token(&spotify).await;
    fs::remove_file(&path).unwrap();
    assert_eq!(token.unwrap(), None);
  }

  #[tokio::test]
  async fn keeps_cache_when_spotify_is_unreachable() {
    let path = cache_path("unreachable");
    fs::write(&path, old_cache(1_629_800_000)).unwrap();
    let spotify = mock_api::client("http://127.0.0.1:1/", path.clone());

    let token = get_cached_token(&spotify).await;
    let contents = fs::read_to_string(&path).unwrap();
    fs::remove_file(&path).unwrap();
    assert!(token.is_err());
    assert_eq!(contents, old_cache(1_629_800_000));
  }

  #[tokio::test]
  async fn asks_again_when_scopes_are_missing() {
    let path = cache_path("scopes");
    fs::write(&path, old_cache(4_000_000_000)).unwrap();
    let mut spotify = mock_api::client("http://127.0.0.1:1/", path.clone());
    spotify.oauth.scopes.insert("user-follow-read".to_string());

    let token = get_cached_token(&spotify).await;
    fs::remove_file(&path).unwrap();
    assert_eq!(token.unwrap(), None);
  }

  #[tokio::test]
  async fn exchanges_code_from_redirect_url() {
    let path = cache_path("code");
    let (url, server) = mock_api::serve(1, |_| ("200 OK", new_token_response()));
    let spotify = mock_api::client(&url, path.clone());

    let wrong_state = "http://localhost:8888/callback?code=abc&state=other";
    assert_eq!(process_token(&spotify, wrong_state).await, None);

    // A pasted url ends with a new line
    let redirect_url = "http://localhost:8888/callback?code=abc&state=state\n";
    let token = process_token(&spotify, redirect_url).await.unwrap();
    let cached_token = parse_cached_token(&fs::read_to_string(&path).unwrap()).unwrap();
    fs::remove_file(&path).unwrap();
    assert_eq!(token.access_token, "new-access");
    assert_eq!(cached_token, token);

    let request = &server.join().unwrap()[0];
    assert!(request.contains("grant_type=authorization_code"));
    assert!(request.contains("code=abc"));
    assert!(request.contains("redirect_uri=http%3A%2F%2Flocalhost%3A8888%2Fcallback"));
  }
}
