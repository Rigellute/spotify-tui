//! A minimal local server to test the requests to Spotify

use rspotify::{AuthCodeSpotify, Config, Credentials, OAuth};
use std::{
  io::{prelude::*, BufReader},
  net::TcpListener,
  path::PathBuf,
  thread::{self, JoinHandle},
};

/// Answer `request_count` requests with the status line (plus any header) and the body returned by
/// `respond`. Joining the handle gives the requests, as `METHOD /path\nheaders\n\nbody`.
pub fn serve(
  request_count: usize,
  respond: impl Fn(&str) -> (&'static str, String) + Send + 'static,
) -> (String, JoinHandle<Vec<String>>) {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let url = format!("http://{}/", listener.local_addr().unwrap());

  let handle = thread::spawn(move || {
    let mut requests = vec![];
    for _ in 0..request_count {
      let (stream, _) = listener.accept().unwrap();
      let mut reader = BufReader::new(stream);
      let mut request = String::new();
      let mut content_length = 0;
      loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim_end();
        if let Some(length) = line.to_lowercase().strip_prefix("content-length: ") {
          content_length = length.parse().unwrap();
        }
        request.push_str(line.trim_end_matches(" HTTP/1.1"));
        request.push('\n');
        if line.is_empty() {
          break;
        }
      }
      let mut body = vec![0; content_length];
      reader.read_exact(&mut body).unwrap();
      request.push_str(&String::from_utf8(body).unwrap());

      let (status, body) = respond(&request);
      let response = format!(
        "HTTP/1.1 {}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        status,
        body.len(),
        body
      );
      reader.get_mut().write_all(response.as_bytes()).unwrap();
      requests.push(request);
    }
    requests
  });

  (url, handle)
}

pub fn client(url: &str, cache_path: PathBuf) -> AuthCodeSpotify {
  let oauth = OAuth {
    redirect_uri: "http://localhost:8888/callback".to_string(),
    state: "state".to_string(),
    scopes: vec!["user-library-read".to_string()].into_iter().collect(),
    ..Default::default()
  };
  let config = Config {
    api_base_url: url.to_string(),
    auth_base_url: url.to_string(),
    cache_path,
    token_cached: true,
    ..Default::default()
  };
  AuthCodeSpotify::with_config(Credentials::new("id", "secret"), oauth, config)
}
