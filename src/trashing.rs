//! Moving entries to the OS trash via the `trash` crate (no custom desktop-portal wrapper).

use std::io;
use std::path::Path;

pub fn delete(path: &Path) -> io::Result<()> {
    trash::delete(path).map_err(io::Error::other)
}
