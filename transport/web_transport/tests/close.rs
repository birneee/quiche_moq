//! A session closed by one side ends at the other without an error of its own.

use std::sync::Mutex;
use std::time::Duration;

use moq_clock::tls;
use moq_core::wire::SessionCloseCode;
use moq_core_async::MoqSession;
use moq_web_transport::tasks::{Task, TaskSession};
use web_transport_quinn::proto::ConnectRequest;

/// The sessions' reasons to close, as they log them.
static CLOSES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Closes;

impl log::Log for Closes {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        let message = record.args().to_string();
        if message.starts_with("closing session") {
            CLOSES.lock().unwrap().push(message);
        }
    }

    fn flush(&self) {}
}

fn spawn(task: Task) {
    tokio::spawn(task);
}

#[tokio::test]
async fn the_peer_of_a_closed_session_does_not_close_it_again() {
    log::set_logger(&Closes).unwrap();
    log::set_max_level(log::LevelFilter::Debug);
    tokio::time::timeout(Duration::from_secs(10), async {
        let (chain, key) = tls::self_signed();
        let client = web_transport_quinn::ClientBuilder::new().with_server_certificates(chain.clone()).unwrap();
        let mut server = web_transport_quinn::ServerBuilder::new().with_addr("127.0.0.1:0".parse().unwrap()).with_certificate(chain, key).unwrap();
        let url: url::Url = format!("https://127.0.0.1:{}", server.local_addr().unwrap().port()).parse().unwrap();

        let served = tokio::spawn(async move {
            let session = server.accept().await.unwrap().ok().await.unwrap();
            let (_session, _requests, driver): (MoqSession, _, _) = moq_web_transport::accept(TaskSession::new(session, spawn)).unwrap();
            driver.await;
        });

        let session = client.connect(ConnectRequest::new(url)).await.unwrap();
        let (session, _requests, driver): (MoqSession, _, _) = moq_web_transport::connect(TaskSession::new(session, spawn)).await.unwrap();
        tokio::spawn(driver);
        session.with(|_, t| t.close_session(SessionCloseCode::NoError, "done")).await.unwrap();
        served.await.unwrap();
    })
    .await
    .expect("test deadline");
    assert!(CLOSES.lock().unwrap().is_empty(), "{:?}", CLOSES.lock().unwrap());
}
