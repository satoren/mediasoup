//! File utilities.

use crate::error::{ms_new_error, Result};
use std::fs::{self, File};
use std::path::Path;

const MS_CLASS: &str = "Utils::File";

/// Ensures that the given file exists, is a regular file and is readable.
pub(crate) fn check_file(file: &Path) -> Result<()> {
    const FUNC: &str = "CheckFile";

    let metadata = fs::metadata(file)
        .map_err(|error| ms_new_error!(FUNC, "cannot read file '{}': {error}", file.display()))?;

    if !metadata.is_file() {
        return Err(ms_new_error!(
            FUNC,
            "'{}' is not a regular file",
            file.display()
        ));
    }

    File::open(file)
        .map(drop)
        .map_err(|error| ms_new_error!(FUNC, "cannot read file '{}': {error}", file.display()))
}
