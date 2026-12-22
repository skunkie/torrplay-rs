// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use serde::Deserialize;

#[derive(Debug)]
pub(crate) struct UnsupportedVersion {
    pub(crate) file: &'static str,
    pub required: u32,
}

impl std::fmt::Display for UnsupportedVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} requires format_version {}", self.file, self.required)
    }
}

// Check the version before decoding fields that may differ between formats.
pub(crate) fn check_version(bytes: &[u8], file: &'static str, required: u32) -> anyhow::Result<()> {
    #[derive(Deserialize)]
    struct Header {
        format_version: Option<u32>,
    }

    let header: Header = serde_json::from_slice(bytes)?;
    anyhow::ensure!(
        header.format_version == Some(required),
        UnsupportedVersion { file, required }
    );
    Ok(())
}
