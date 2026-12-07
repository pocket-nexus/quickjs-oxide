//! Public embedding API for the native Perceus-UI TSX + Composable FBIP Elm compiler.

use std::path::Path;

pub use crate::engine::compiler::ui::{UiBundleOptions, UiBundleOutput, UiTarget};

/// Bundles and lowers a Perceus-UI `.ts` / `.tsx` entry file from the local filesystem
/// into a combined TypeScript (or JavaScript when `options.strip_types` is set) script
/// and deterministic `styles.json` table.
///
/// # Errors
/// Returns an error description if module resolution fails or a TSX / `$tx` / `$focus`
/// construct is malformed.
pub fn bundle_perceus_ui_file(
    entry_path: &Path,
    options: &UiBundleOptions,
) -> Result<UiBundleOutput, String> {
    crate::engine::compiler::ui::bundle_ui_file(entry_path, options)
}

/// Bundles and lowers a Perceus-UI module graph using a custom `(importer, specifier) -> (key, source)` loader.
///
/// # Errors
/// Returns an error description if the loader fails, a circular import is encountered,
/// or a TSX / `$tx` / `$focus` construct is malformed.
pub fn bundle_perceus_ui_with_loader<F>(
    entry_key: &str,
    options: &UiBundleOptions,
    loader: F,
) -> Result<UiBundleOutput, String>
where
    F: FnMut(&str, &str) -> Result<(String, String), String>,
{
    crate::engine::compiler::ui::bundle_ui_with_loader(entry_key, options, loader)
}
