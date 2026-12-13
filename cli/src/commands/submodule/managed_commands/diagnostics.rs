// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

pub(super) fn report_skipped_checkouts(
    ui: &Ui,
    skipped: Vec<(PathBuf, jj_lib::working_copy::CheckoutStats)>,
) -> std::io::Result<()> {
    for (directory, stats) in skipped {
        writeln!(
            ui.warning_default(),
            "Skipped {} conflicting working-copy updates in submodule {}.",
            stats.skipped_files,
            directory.display(),
        )?;
    }
    Ok(())
}
