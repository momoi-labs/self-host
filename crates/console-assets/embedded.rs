use self_host_console_assets::{Bundle, inventory, rust_embed};

#[derive(rust_embed::RustEmbed)]
#[folder = "console/dist/"]
#[crate_path = "rust_embed"]
struct Assets;

inventory::submit!(Bundle {
    get: Assets::get,
    iter: <Assets as rust_embed::RustEmbed>::iter
});
