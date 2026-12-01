#![doc = include_str!("../README.md")]

use moq_web_transport::tasks::TaskSession;

// web-transport-noq has only the async traits
moq_web_transport::quinn_api!(web_transport_noq, |session| TaskSession::new(session, moq_web_transport::tokio::spawn));
