// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Run in a separate process because registering WSL makes `/wsl:` remote even outside Windows.

#![cfg(feature = "sys")]

use std::path::{Path, PathBuf};

use ned_platform::fs::ssh::register_method;
use ned_platform::remote::wsl::{self, Feature, job_dir, set_run_inside};

#[test]
fn a_feature_runs_inside_or_on_windows_in_the_share() {
    register_method(wsl::METHOD);
    let folder = Path::new("/wsl:Debian:/home/me/p");
    let share = PathBuf::from(r"\\wsl.localhost\Debian\home\me\p");
    for feature in Feature::ALL {
        let inside = Feature::INSIDE_BY_DEFAULT.contains(&feature);
        let expected = if inside {
            folder.to_path_buf()
        } else {
            share.clone()
        };
        assert_eq!(
            job_dir(feature, folder),
            expected,
            "{} by default",
            feature.name()
        );
    }
    assert_eq!(
        job_dir(Feature::Compile, Path::new("/wsl:root@Debian:/etc")),
        PathBuf::from(r"\\wsl.localhost\Debian\etc"),
        "as root too: Windows reaches the same folder"
    );
    assert_eq!(
        job_dir(Feature::Compile, Path::new("/wsl:Debian:~/p")),
        Path::new("/wsl:Debian:~/p"),
        "a home not known yet: it stays inside"
    );
    assert_eq!(
        job_dir(Feature::Compile, Path::new("/ssh:dev@box:/srv/app")),
        Path::new("/ssh:dev@box:/srv/app"),
        "an ssh host runs everything"
    );
    assert_eq!(wsl::distro_of(folder).as_deref(), Some("Debian"));
    assert_eq!(wsl::distro_of(Path::new("/ssh:box:/srv")), None);

    set_run_inside([Feature::Compile, Feature::Terminal]);
    assert_eq!(job_dir(Feature::Compile, folder), folder, "compile moved inside");
    assert_eq!(job_dir(Feature::Terminal, folder), folder);
    assert_eq!(job_dir(Feature::Shell, folder), share);
    assert_eq!(job_dir(Feature::Git, folder), share, "git moved to Windows");
    assert_eq!(job_dir(Feature::Lsp, folder), share);
    set_run_inside(Feature::INSIDE_BY_DEFAULT);
    assert_eq!(job_dir(Feature::Git, folder), folder);
}
