// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use anyhow::Result;

use crate::args::Args;
use crate::golden;
use crate::repo::Repo;
use crate::report::{self, Status};

pub fn run(repo: &Repo, mut args: Args) -> Result<Status> {
    let filters = args.tail();
    let [suite] = args
        .positionals()?
        .try_into()
        .map_err(|_| report::usage("usage: bless <suite> [-- filters]"))?;
    golden::run_suite(repo, &suite, &filters, true)
}
