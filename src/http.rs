//! Asks an outside service, tries again when that can help, and never repeats its address or its words in
//! an error, because either can hold a key.

use std::{
    collections::HashMap,
    iter,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use bytes::Bytes;
use recloser::Recloser;
use serde_json::Value;
use tracing::{Span, dispatcher};
use ureq::{Agent, http::StatusCode};
use url::Url;

const TRIES: u32 = 4;
const LONGEST_WAIT: Duration = Duration::from_secs(65);

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum Fault {
    /// The service works and doesn't know what we asked for.
    #[error("{0} doesn't know it")]
    Unknown(&'static str),
    /// It works and refuses to answer, by this status.
    #[error("{0} answered {1}")]
    Refused(&'static str, u16),
    #[error("{0} {1}")]
    Failed(&'static str, String),
}

/// Never part of the address, so whoever writes that down doesn't write down a key.
#[derive(Clone, Copy)]
pub enum Key<'a> {
    None,
    Bearer(&'a str),
    Parameter(&'static str, &'a str),
    /// Who asks, for a service that wants another answer than this program's name. It can be private too.
    Caller(&'a str),
}

/// What the sources need, so that a test can answer in place of the internet.
pub trait Ask: Sync {
    fn get(&self, service: &'static str, url: &str, key: Key) -> Result<Bytes, Fault>;

    fn json(&self, service: &'static str, url: &str, key: Key) -> Result<Value, Fault> {
        let answer = self.get(service, url, key)?;
        serde_json::from_slice(&answer).map_err(|_| Fault::Failed(service, "sent something that isn't JSON".into()))
    }
}

const AT_ONCE: usize = 8;

/// Does the same for many things, a few at a time. The order is lost.
pub fn at_once<T: Sync, R: Send>(all: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let waiting = Mutex::new(all.iter());
    let next = || waiting.lock().ok()?.next();
    // A new thread has neither the log nor the run that its lines belong to.
    let (log, run) = (dispatcher::get_default(Clone::clone), Span::current());
    let work = || run.in_scope(|| iter::from_fn(next).map(&work).collect::<Vec<R>>());
    let worker = || dispatcher::with_default(&log, work);
    thread::scope(|scope| {
        let workers: Vec<_> = (0..AT_ONCE.min(all.len())).map(|_| scope.spawn(worker)).collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap_or_default())
            .collect()
    })
}

/// So many questions in a row without an answer mean that the service is down, and not that one of them is bad.
const DOWN: usize = 2 * AT_ONCE;
/// Then nobody asks it for so long.
const REST: Duration = Duration::from_secs(300);

pub struct Http {
    agent: Agent,
    /// One for each host. When each of a thousand questions is tried again on its own, a service that is down holds up
    /// the run for hours, and with it everything that the others have.
    breakers: Mutex<HashMap<String, Arc<Recloser>>>,
}

impl Http {
    pub fn new() -> Self {
        let config = Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false)
            .user_agent("ne-data (+https://github.com/nousergon/ne-data)")
            .build();
        Self {
            agent: config.into(),
            breakers: Mutex::default(),
        }
    }

    fn breaker(&self, url: &str) -> Option<Arc<Recloser>> {
        let host = Url::parse(url).ok()?.host_str()?.to_owned();
        let mut breakers = self.breakers.lock().ok()?;
        let new = || breaker(&host);
        Some(breakers.entry(host.clone()).or_insert_with(new).clone())
    }

    fn attempt(&self, service: &'static str, url: &str, key: Key) -> Result<Bytes, Fault> {
        let mut problem = String::new();
        for attempt in 0..TRIES {
            let request = self.agent.get(url);
            let request = match key {
                Key::None => request,
                Key::Bearer(key) => request.header("Authorization", format!("Bearer {key}")),
                Key::Parameter(name, key) => request.query(name, key),
                Key::Caller(who) => request.header("User-Agent", who),
            };
            let mut wait = Duration::from_secs(1 << attempt);
            match request.call() {
                Ok(mut answer) => {
                    let status = answer.status();
                    if status == StatusCode::NOT_FOUND {
                        return Err(Fault::Unknown(service));
                    }
                    if status.is_success() {
                        match answer.body_mut().with_config().limit(64 << 20).read_to_vec() {
                            Ok(value) => return Ok(value.into()),
                            Err(_) => problem = "sent only a part".into(),
                        }
                    } else {
                        problem = format!("answered {}", status.as_u16());
                        if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
                            return Err(Fault::Refused(service, status.as_u16()));
                        }
                        let asked = answer
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok()?.parse().ok());
                        // Polygon's free plan counts calls per minute and doesn't say how long to wait.
                        wait = match asked {
                            Some(seconds) => Duration::from_secs(seconds),
                            None if status == StatusCode::TOO_MANY_REQUESTS => wait * 15,
                            None => wait,
                        };
                    }
                }
                Err(ureq::Error::Timeout(_)) => problem = "didn't answer in time".into(),
                Err(_) => problem = "can't be reached".into(),
            }
            if attempt + 1 < TRIES {
                thread::sleep(wait.min(LONGEST_WAIT));
            }
        }
        Err(Fault::Failed(service, problem))
    }
}

/// It logs when it opens and closes, with the host as its name.
fn breaker(host: &str) -> Arc<Recloser> {
    let breaker = Recloser::custom().closed_len(DOWN).half_open_len(1).open_wait(REST);
    Arc::new(breaker.error_rate(1.0).name(host.to_owned()).build())
}

impl Ask for Http {
    fn get(&self, service: &'static str, url: &str, key: Key) -> Result<Bytes, Fault> {
        let Some(breaker) = self.breaker(url) else {
            return self.attempt(service, url, key);
        };
        let no_answer = |fault: &Fault| matches!(fault, Fault::Failed(..));
        breaker
            .call_with(no_answer, || self.attempt(service, url, key))
            .map_err(|error| match error {
                recloser::Error::Inner(fault) => fault,
                recloser::Error::Rejected => Fault::Failed(service, "is down".into()),
            })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    use super::*;

    fn serve(answers: Vec<&'static str>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0; 4096]);
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });
        address
    }

    #[test]
    fn one_bad_answer_fails_the_run() {
        let address = serve(vec![
            "HTTP/1.1 503 x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        ]);
        assert_eq!(Http::new().json("test", &address, Key::None), Ok(serde_json::json!({})));
    }

    #[test]
    fn a_service_that_is_down_holds_up_the_run() {
        let breaker = breaker("test");
        let no_answer = || breaker.call(|| Err::<(), ()>(()));
        // One answer among them, and it isn't down.
        for _ in 0..DOWN {
            no_answer().unwrap_err();
        }
        breaker.call(|| Ok::<(), ()>(())).unwrap();
        for _ in 0..DOWN {
            assert!(matches!(no_answer(), Err(recloser::Error::Inner(()))));
        }
        assert!(matches!(no_answer(), Err(recloser::Error::Rejected)));
    }

    #[test]
    fn a_service_that_refuses_some_questions_counts_as_down() {
        let unknown = "HTTP/1.1 404 x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let refused = "HTTP/1.1 403 x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let mut answers = [unknown, refused].repeat(DOWN);
        answers.push("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        let count = answers.len();
        let address = serve(answers);
        let http = Http::new();
        for _ in 1..count {
            http.json("test", &address, Key::None).unwrap_err();
        }
        assert_eq!(http.json("test", &address, Key::None), Ok(serde_json::json!({})));
    }

    #[test]
    fn a_warning_from_a_worker_is_lost() {
        let heard = std::sync::Arc::new(Mutex::new(Vec::new()));
        let log = tracing_subscriber::fmt().with_writer({
            let heard = heard.clone();
            move || Ear(heard.clone())
        });
        tracing::subscriber::with_default(log.finish(), || {
            let _run = tracing::info_span!("run", id = "r1").entered();
            at_once(&[()], |()| tracing::warn!("trouble"));
        });
        let heard = String::from_utf8(heard.lock().unwrap().clone()).unwrap();
        assert!(heard.contains("r1") && heard.contains("trouble"), "{heard}");
    }

    struct Ear(std::sync::Arc<Mutex<Vec<u8>>>);

    impl Write for Ear {
        fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend(line);
            Ok(line.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_key_reaches_the_log() {
        let address = serve(vec![
            "HTTP/1.1 403 x\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
        ]);
        let fault = Http::new()
            .json("test", &format!("{address}/?api_key=secret"), Key::None)
            .unwrap_err();
        assert_eq!(fault.to_string(), "test answered 403");
    }
}
