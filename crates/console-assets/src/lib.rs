use std::borrow::Cow;

pub use inventory;
pub use rust_embed;
use rust_embed::{EmbeddedFile, Filenames};

pub struct Bundle {
    pub get: fn(&str) -> Option<EmbeddedFile>,
    pub iter: fn() -> Filenames,
}

#[cfg(debug_assertions)]
fn bundle() -> &'static Bundle {
    use rust_embed::RustEmbed;

    #[derive(RustEmbed)]
    #[folder = "../../console/dist/"]
    struct Assets;

    static FILES: Bundle = Bundle {
        get: Assets::get,
        iter: <Assets as RustEmbed>::iter,
    };
    &FILES
}

#[cfg(not(debug_assertions))]
inventory::collect!(Bundle);

#[cfg(not(debug_assertions))]
fn bundle() -> &'static Bundle {
    inventory::iter::<Bundle>
        .into_iter()
        .next()
        .expect("missing console bundle")
}

#[inline(never)]
pub fn get(path: &str) -> Option<Cow<'static, [u8]>> {
    (bundle().get)(path).map(|file| file.data)
}

#[inline(never)]
pub fn contains(path: &str) -> bool {
    iter().any(|asset| asset == path)
}

#[inline(never)]
pub fn iter() -> Filenames {
    (bundle().iter)()
}
