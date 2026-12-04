pub mod live;
pub mod platform;
pub mod settings;
pub mod state;

// These allowances are limited to the Rust emitted by the Slint compiler.
#[allow(unsafe_code, clippy::expect_used, clippy::todo, clippy::unwrap_used)]
pub mod ui {
    slint::include_modules!();
}
