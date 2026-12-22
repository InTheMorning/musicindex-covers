#![cfg(debug_assertions)]

use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};

use musicindex_covers::{
    CoverKeys, GuardedOriginals, LibCoverKeys, OriginalOutcome, Originals, Validators,
    cover_user_agent,
};
use musicindex_fetch_guard::GuardedFetch;
use tempfile::TempDir;
use tokio::runtime::{Builder, Runtime};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path},
};

const ETAG: &str = "\"cover\"";
const LAST_MODIFIED: &str = "Mon, 21 Dec 2026 12:00:00 GMT";

#[test]
fn the_user_agent_includes_the_contact_url() {
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        cover_user_agent("https://musicindex.org"),
        format!("musicindex-covers/{version} (+https://musicindex.org)")
    );
    assert_eq!(
        cover_user_agent("https://example.org/contact"),
        format!("musicindex-covers/{version} (+https://example.org/contact)")
    );
}

struct Server {
    runtime: Runtime,
    mock: MockServer,
    folder: TempDir,
}

impl Server {
    fn start() -> Self {
        let runtime = Builder::new_current_thread().enable_all().build().unwrap();
        let mock = runtime.block_on(MockServer::start());
        Self {
            runtime,
            mock,
            folder: tempfile::tempdir().unwrap(),
        }
    }

    fn respond(&self, route: &str, response: ResponseTemplate) {
        self.runtime.block_on(
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(response)
                .mount(&self.mock),
        );
    }

    fn url(&self, route: &str) -> String {
        format!("{}{}", self.mock.uri(), route)
    }

    fn target(&self) -> PathBuf {
        self.folder.path().join("original")
    }

    fn downloader(&self) -> GuardedOriginals {
        let guard = GuardedFetch::new("musicindex-covers-test")
            .accept_address_for_tests(*self.mock.address());
        GuardedOriginals::with_guard(guard).unwrap()
    }

    fn download(&self, url: &str, validators: Option<&Validators>) -> OriginalOutcome {
        self.downloader()
            .download(url, validators, &self.target(), &HashSet::new())
    }

    fn requests(&self) -> Vec<Request> {
        self.runtime
            .block_on(self.mock.received_requests())
            .unwrap()
    }
}

fn validators(url: &str) -> Validators {
    Validators {
        etag: Some(ETAG.into()),
        last_modified: Some(LAST_MODIFIED.into()),
        url: Some(url.into()),
    }
}

fn cover_response() -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("ETag", ETAG)
        .insert_header("Last-Modified", LAST_MODIFIED)
        .set_body_bytes(b"cover".to_vec())
}

fn body_with_validators(url: &str) -> OriginalOutcome {
    OriginalOutcome::Body {
        etag: Some(ETAG.into()),
        last_modified: Some(LAST_MODIFIED.into()),
        validator_url: Some(url.into()),
    }
}

fn assert_conditions(request: &Request) {
    assert_eq!(request.headers["if-none-match"], ETAG);
    assert_eq!(request.headers["if-modified-since"], LAST_MODIFIED);
}

fn assert_no_conditions(request: &Request) {
    assert!(!request.headers.contains_key("if-none-match"));
    assert!(!request.headers.contains_key("if-modified-since"));
}

#[test]
fn a_200_writes_the_body_and_returns_validators_for_the_hop_url() {
    let server = Server::start();
    server.respond("/cover", cover_response());
    let url = server.url("/cover");
    assert_eq!(server.download(&url, None), body_with_validators(&url));
    assert_eq!(fs::read(server.target()).unwrap(), b"cover");
}

#[test]
fn a_body_without_validators_has_no_validator_url() {
    let server = Server::start();
    server.respond(
        "/cover",
        ResponseTemplate::new(200).set_body_string("cover"),
    );
    assert_eq!(
        server.download(&server.url("/cover"), None),
        OriginalOutcome::Body {
            etag: None,
            last_modified: None,
            validator_url: None,
        }
    );
}

#[test]
fn a_redirect_to_another_url_sends_no_validators_to_that_url() {
    // The validators belong to one exact URL, so a different host is one case of this rule.
    let server = Server::start();
    let start = server.url("/start");
    let end = server.url("/end");
    server.respond(
        "/start",
        ResponseTemplate::new(302).insert_header("Location", end.as_str()),
    );
    server.respond("/end", cover_response());

    assert_eq!(
        server.download(&start, Some(&validators(&start))),
        body_with_validators(&end)
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].url.path(), "/start");
    assert_eq!(requests[1].url.path(), "/end");
    assert_conditions(&requests[0]);
    assert_no_conditions(&requests[1]);
}

#[test]
fn the_next_hop_starts_500_ms_after_a_redirect() {
    let server = Server::start();
    server.respond(
        "/start",
        ResponseTemplate::new(302).insert_header("Location", "/end"),
    );
    server.respond("/end", cover_response());
    let started = Instant::now();
    server.download(&server.url("/start"), None);
    assert_eq!(server.requests().len(), 2);
    assert!(started.elapsed() >= Duration::from_millis(500));
}

#[test]
fn a_changed_redirect_sends_no_conditions_to_any_hop() {
    let server = Server::start();
    server.respond(
        "/start",
        ResponseTemplate::new(301).insert_header("Location", "/new"),
    );
    server.respond("/new", cover_response());

    let start = server.url("/start");
    let new = server.url("/new");
    assert_eq!(
        server.download(&start, Some(&validators(&server.url("/old")))),
        body_with_validators(&new)
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_no_conditions(request);
    }
}

#[test]
fn a_304_returns_not_modified_after_a_request_with_conditions() {
    let server = Server::start();
    server.respond("/cover", ResponseTemplate::new(304));
    let url = server.url("/cover").replacen("http://", "HTTP://", 1);
    assert_eq!(
        server.download(&url, Some(&validators(&url))),
        OriginalOutcome::NotModified
    );
    assert_conditions(&server.requests()[0]);
    assert!(!server.target().exists());
}

#[test]
fn throttling_returns_a_retry_delay_in_seconds() {
    let server = Server::start();
    server.respond(
        "/cover",
        ResponseTemplate::new(429).insert_header("Retry-After", "120"),
    );
    assert_eq!(
        server.download(&server.url("/cover"), None),
        OriginalOutcome::Throttled {
            host: server.mock.address().ip().to_string(),
            retry_after: Some(Duration::from_secs(120)),
        }
    );
}

#[test]
fn a_503_with_an_incomplete_body_stops_the_host() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = BufReader::new(stream.try_clone().unwrap()).lines();
        while !request.next().unwrap().unwrap().is_empty() {}
        stream
            .write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 120\r\n\
                  Content-Length: 100\r\n\r\npart",
            )
            .unwrap();
    });
    let guard = GuardedFetch::new("musicindex-covers-test").accept_address_for_tests(address);
    let folder = tempfile::tempdir().unwrap();
    let outcome = GuardedOriginals::with_guard(guard).unwrap().download(
        &format!("http://{address}/cover"),
        None,
        &folder.path().join("original"),
        &HashSet::new(),
    );
    server.join().unwrap();
    assert_eq!(
        outcome,
        OriginalOutcome::Throttled {
            host: "127.0.0.1".into(),
            retry_after: Some(Duration::from_secs(120)),
        }
    );
}

#[test]
fn throttling_accepts_an_http_date_for_the_retry_time() {
    let server = Server::start();
    let date_text = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(120));
    let date = httpdate::parse_http_date(&date_text).unwrap();
    server.respond(
        "/cover",
        ResponseTemplate::new(503).insert_header("Retry-After", date_text.as_str()),
    );
    let before = SystemTime::now();
    let outcome = server.download(&server.url("/cover"), None);
    let after = SystemTime::now();
    let OriginalOutcome::Throttled {
        host,
        retry_after: Some(delay),
    } = outcome
    else {
        panic!("Expected a retry delay. Received {outcome:?}");
    };
    assert_eq!(host, server.mock.address().ip().to_string());
    assert!((before + delay..=after + delay).contains(&date));
}

#[test]
fn throttling_with_an_invalid_retry_value_has_no_delay() {
    let server = Server::start();
    server.respond(
        "/cover",
        ResponseTemplate::new(503).insert_header("Retry-After", "+120"),
    );
    assert_eq!(
        server.download(&server.url("/cover"), None),
        OriginalOutcome::Throttled {
            host: server.mock.address().ip().to_string(),
            retry_after: None,
        }
    );
}

#[test]
fn a_redirect_to_a_stopped_host_sends_no_request_to_that_host() {
    let server = Server::start();
    let end = format!("http://localhost:{}/end", server.mock.address().port());
    server.respond(
        "/start",
        ResponseTemplate::new(302).insert_header("Location", end.as_str()),
    );
    let outcome = server.downloader().download(
        &server.url("/start"),
        None,
        &server.target(),
        &HashSet::from(["localhost".into()]),
    );
    assert_eq!(
        outcome,
        OriginalOutcome::Throttled {
            host: "localhost".into(),
            retry_after: None,
        }
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/start");
}

#[test]
fn a_fourth_redirect_fails_before_the_next_request() {
    let server = Server::start();
    for step in 0..4 {
        server.respond(
            &format!("/{step}"),
            ResponseTemplate::new(302).insert_header("Location", format!("/{}", step + 1).as_str()),
        );
    }
    let outcome = server.download(&server.url("/0"), None);
    assert!(
        matches!(outcome, OriginalOutcome::Failed(reason) if reason.contains("too many redirects"))
    );
    let paths: Vec<_> = server
        .requests()
        .iter()
        .map(|request| request.url.path().to_owned())
        .collect();
    assert_eq!(paths, ["/0", "/1", "/2", "/3"]);
}

#[test]
fn a_body_larger_than_115_mib_fails() {
    let server = Server::start();
    server.respond(
        "/cover",
        ResponseTemplate::new(200).set_body_bytes(vec![0; 115 * 1024 * 1024 + 1]),
    );
    let outcome = server.download(&server.url("/cover"), None);
    assert!(
        matches!(outcome, OriginalOutcome::Failed(reason) if reason.contains("120586240 bytes"))
    );
    assert!(!server.target().exists());
}

#[test]
fn the_production_guard_refuses_a_nonpublic_address_before_it_sends_a_request() {
    let server = Server::start();
    let outcome = GuardedOriginals::new(&cover_user_agent("https://musicindex.org"))
        .unwrap()
        .download(
            &server.url("/cover"),
            None,
            &server.target(),
            &HashSet::new(),
        );
    assert!(
        matches!(outcome, OriginalOutcome::Failed(reason) if reason.contains("private or reserved address"))
    );
    assert!(server.requests().is_empty());
}

#[test]
fn the_key_uses_the_original_url_text() {
    assert_eq!(
        LibCoverKeys.key("https://Example.com/a b.jpg"),
        "3c057078241b639af5818712c5e5f6f9"
    );
}
