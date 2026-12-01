//! Generates the bindings, e.g. `uniffi-bindgen generate --library libmoq_uniffi.so --language python --out-dir out`.

fn main() {
    uniffi::uniffi_bindgen_main()
}
