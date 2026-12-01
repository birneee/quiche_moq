//! The clock app in a browser against the native quinn time server, see `run-test.sh`: it passes the server's
//! URL and certificate hash at compile time.
#![cfg(target_family = "wasm")]

use moq_wasm::Trust;
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};

wasm_bindgen_test_configure!(run_in_browser);

#[wasm_bindgen_test]
async fn subscribe_receives_times() {
    let (Some(url), Some(hash)) = (option_env!("MOQ_WASM_URL"), option_env!("MOQ_WASM_CERT_HASH")) else {
        panic!("run by run-test.sh, it starts the server");
    };
    let (session, _) = moq_wasm::connect(url, Trust::certificate_hash(hash).unwrap()).await.expect("connect");
    moq_clock::receive_times(&session).await;
}
