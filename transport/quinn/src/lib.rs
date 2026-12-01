#![doc = include_str!("../README.md")]

moq_web_transport::quinn_api!(web_transport_quinn, std::convert::identity);
