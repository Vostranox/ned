// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use ned_app::assemble::ServiceOverrides;
use ned_app::headless::{Harness, HarnessOpts};
use ned_core::value::Value;
use ned_lua::{UnitOptions, Vm, unit};

fn harness() -> Harness {
    harness_with(&[
        (
            "lazy/ned-plugin.toml",
            "name = \"lazy\"\n[lazy]\ncommands = [\"lazy.hi\"]\n",
        ),
        ("lazy/lua/lazy/init.lua", "return {}"),
    ])
}

fn harness_with(files: &[(&str, &str)]) -> Harness {
    harness_on(files, ServiceOverrides::default())
}

fn harness_on(files: &[(&str, &str)], services: ServiceOverrides) -> Harness {
    let files = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect();
    Harness::new(HarnessOpts {
        files,
        services,
        ..HarnessOpts::default()
    })
    .expect("the harness starts")
}

fn add(h: &mut Harness, name: &str) {
    let dir = h.path(name);
    config(
        h,
        "init.lua",
        format!("ned.pkg.add {{ {name:?}, dir = {:?} }}", dir.display()),
    );
    h.settle();
}

fn state_of(h: &mut Harness, name: &str) -> String {
    lua(
        h,
        &format!("ned.pkg.get({name:?}) and ned.pkg.get({name:?}).state"),
    )
}

fn config(h: &mut Harness, name: &'static str, source: String) {
    let report = h
        .run("config", move |core| async move {
            unit::run_source(&core, name, source.as_bytes(), &UnitOptions::evaluation())
        })
        .expect("the unit ran");
    assert!(report.ok(), "{:?}", report.lines());
}

fn lua(h: &mut Harness, expr: &str) -> String {
    let source = format!("return tostring({expr})");
    h.run("eval", move |core| async move {
        let vm = Vm::of(&core).expect("a VM");
        match vm.eval(&core, "test", &source) {
            Ok(Value::Str(s)) => s.to_string(),
            other => format!("{other:?}"),
        }
    })
    .expect("evaluated")
}

fn rollback(h: &mut Harness, name: &'static str) {
    let rolled = h
        .run("rollback", move |core| async move {
            core.update(|cx| {
                let unit = cx
                    .editor()
                    .units
                    .iter()
                    .find(|(_, u)| &*u.name == name)
                    .map(|(id, _)| id)
                    .expect("the adding unit");
                ned_core::unit::rollback(cx, unit)
            })
            .expect("free")
        })
        .expect("rolled back");
    assert!(rolled > 0);
}

#[test]
fn rollback_removes_only_the_units_own_packages_and_unshared_dependencies() {
    let mut h = harness_with(&[
        ("first/lua/first.lua", "return 1"),
        ("second/lua/second.lua", "return 2"),
        ("shared/lua/shared.lua", "return 3"),
        ("library/lua/library.lua", "return 4"),
    ]);
    let first = h.path("first");
    let second = h.path("second");
    let shared = h.path("shared");
    let library = h.path("library");
    config(
        &mut h,
        "project.lua",
        format!(
            r#"
            ned.pkg.add {{ "file:" .. {first:?}, deps = {{ "file:" .. {shared:?} }},
              lazy = {{ keys = {{ {{ "global", "<f8>", "first.go" }} }} }},
              config = function() ran = true end }}
            ned.pkg.add {{ "file:" .. {first:?}, name = "old", enabled = false }}
            ned.pkg.add {{ "file:" .. {library:?}, lazy = {{ commands = {{ "library.show" }} }},
              config = function() ran = true end }}
            "#
        ),
    );
    config(
        &mut h,
        "init.lua",
        format!(
            r#"
            ned.pkg.add {{ "file:" .. {second:?}, deps = {{ "file:" .. {shared:?}, "file:" .. {library:?} }} }}
            ned.pkg.add {{ "file:" .. {second:?}, name = "old" }}
            "#
        ),
    );
    assert_eq!(state_of(&mut h, "first"), "lazy");
    assert_eq!(state_of(&mut h, "library"), "lazy");
    assert_eq!(state_of(&mut h, "second"), "loaded");
    assert_eq!(
        lua(&mut h, "table.concat(ned.pkg.info('second').deps, ',')"),
        "shared,library"
    );
    assert_eq!(lua(&mut h, "require('first')"), "1");
    assert_eq!(lua(&mut h, "require('shared')"), "3");
    assert_eq!(lua(&mut h, "ned.keymap.lookup('<f8>').cmd"), "first.go");
    rollback(&mut h, "project.lua");
    assert_eq!(state_of(&mut h, "first"), "nil");
    assert_eq!(lua(&mut h, "ned.command.describe('first.go')"), "nil");
    assert_eq!(lua(&mut h, "package.loaded.first"), "nil");
    assert_eq!(lua(&mut h, "pcall(require, 'first')"), "false");
    assert_eq!(lua(&mut h, "ran"), "nil");
    assert_eq!(state_of(&mut h, "old"), "loaded");
    assert_eq!(state_of(&mut h, "shared"), "loaded");
    assert_eq!(lua(&mut h, "package.loaded.shared"), "3");
    assert_eq!(state_of(&mut h, "library"), "loaded");
    assert_eq!(lua(&mut h, "ned.command.describe('library.show')"), "nil");
    assert_eq!(lua(&mut h, "require('library')"), "4");
    rollback(&mut h, "init.lua");
    assert_eq!(state_of(&mut h, "shared"), "nil");
    assert_eq!(state_of(&mut h, "library"), "nil");
    assert_eq!(lua(&mut h, "package.path"), "");
    assert_eq!(lua(&mut h, "package.loaded.shared"), "nil");
}

#[test]
fn a_failed_unit_withdraws_packages_before_the_loader_runs() {
    let mut h = harness();
    let dir = h.path("lazy/lua");
    let source = format!(
        "ned.pkg.add {{ 'file:' .. {dir:?}, config = function() ran = true end }}
         ned.pkg.add {{ 'github:example/ned-off', enabled = false }}
         error('broken init')"
    );
    let report = h
        .run("init", move |core| async move {
            unit::run_source(&core, "init.lua", source.as_bytes(), &UnitOptions::evaluation())
        })
        .expect("init ran");
    assert!(!report.ok());
    assert_eq!(lua(&mut h, "#ned.pkg.status()"), "0");
    assert_eq!(lua(&mut h, "ran"), "nil");
}

#[test]
fn startup_can_require_from_the_first_admitted_local_package() {
    let mut h = harness_with(&[
        ("old/ned-plugin.toml", "name = 'old'\nned = '>=9'"),
        ("old/lua/helper.lua", "return 'old'"),
        ("new/lua/helper.lua", "return 'new'"),
        ("new/lua/new.lua", "return {}"),
        ("last/lua/helper.lua", "return 'last'"),
        ("last/lua/last.lua", "return {}"),
    ]);
    let (old, new, last) = (h.path("old"), h.path("new"), h.path("last"));
    let source = format!(
        "ned.pkg.add {{ 'old', dir = {old:?} }}
         ned.pkg.add {{ 'new', dir = {new:?} }}
         ned.pkg.add {{ 'last', dir = {last:?} }}
         assert(require('helper') == 'new')"
    );
    let report = h
        .run("startup", move |core| async move {
            unit::run_source(&core, "init.lua", source.as_bytes(), &UnitOptions::startup())
        })
        .expect("startup ran");
    assert!(report.ok(), "{:?}", report.lines());
    h.settle();
    assert_eq!(state_of(&mut h, "old"), "failed");
    assert_eq!(state_of(&mut h, "new"), "loaded");
    rollback(&mut h, "init.lua");
    assert_eq!(lua(&mut h, "package.path"), "");
}

#[test]
fn dropping_one_local_package_keeps_the_other_modules_in_its_directory() {
    let mut h = harness_with(&[
        ("shared/lua/one.lua", "return 1"),
        ("shared/lua/two.lua", "return {}"),
        ("shared/lua/extra.lua", "return 3"),
    ]);
    let dir = h.path("shared");
    for name in ["one", "two"] {
        config(&mut h, name, format!("ned.pkg.add {{ {name:?}, dir = {dir:?} }}"));
    }
    h.settle();
    config(&mut h, "caller", "saved = require('two')".to_owned());
    rollback(&mut h, "one");
    assert_eq!(lua(&mut h, "package.loaded.one"), "nil");
    assert_eq!(lua(&mut h, "package.loaded.two == saved"), "true");
    assert_eq!(lua(&mut h, "require('extra')"), "3");
    rollback(&mut h, "two");
    assert_eq!(lua(&mut h, "package.loaded.extra"), "nil");
}

#[test]
fn only_admitted_local_packages_supply_modules() {
    let refused = "name = 'tool'\nned = '>=9'\n";
    let mut h = harness_with(&[
        ("old/ned-plugin.toml", refused),
        ("old/lua/tool.lua", "ran = 'old'"),
        ("new/lua/tool.lua", "ran = 'new'"),
        ("new/lua/extra.lua", "return 42"),
    ]);
    let (old, new) = (h.path("old"), h.path("new"));
    config(
        &mut h,
        "init.lua",
        format!(
            "ned.pkg.add {{ 'old', dir = {old:?}, main = 'tool' }}
             ned.pkg.add {{ 'new', dir = {new:?}, main = 'tool' }}"
        ),
    );
    h.settle();
    assert_eq!(state_of(&mut h, "old"), "failed");
    assert_eq!(lua(&mut h, "ran"), "new");
    assert_eq!(lua(&mut h, "require('extra')"), "42");
    h.fixture()
        .write("new/ned-plugin.toml", refused)
        .expect("manifest");
    h.keys("M-x pkg.reload RET new RET").settle();
    assert_eq!(state_of(&mut h, "new"), "failed");
    assert_eq!(lua(&mut h, "package.path"), "");
    assert_eq!(lua(&mut h, "package.loaded.extra"), "nil");
    assert_eq!(lua(&mut h, "pcall(require, 'extra')"), "false");
}

#[test]
fn local_setup_can_replace_itself_without_keeping_its_commands() {
    let mut h = harness_with(&[
        (
            "old/lua/demo.lua",
            "return {setup = function(opts)
               ned.command.define('demo.old', {doc = 'Old command.', run = function() end})
               ned.pkg.add { 'demo', dir = opts.dir }
             end}",
        ),
        ("new/ned-plugin.toml", "name = 'demo'\nmain = 'replacement'\n"),
        (
            "new/lua/replacement.lua",
            "return {setup = function() ran = true end}",
        ),
    ]);
    let (old, new) = (h.path("old"), h.path("new"));
    config(
        &mut h,
        "init.lua",
        format!("ned.pkg.add {{ 'demo', dir = {old:?}, opts = {{ dir = {new:?} }} }}"),
    );
    h.settle();
    assert_eq!(state_of(&mut h, "demo"), "loaded");
    assert_eq!(lua(&mut h, "ran"), "true");
    assert_eq!(lua(&mut h, "ned.command.describe('demo.old')"), "nil");
    rollback(&mut h, "init.lua");
    assert_eq!(state_of(&mut h, "demo"), "nil");
}

#[test]
fn local_setup_stops_at_a_repeated_source() {
    let mut h = harness_with(&[
        (
            "one/lua/demo.lua",
            "return {setup = function()
               visits = (visits or '') .. '1'
               assert(#visits < 3)
               ned.pkg.add { 'demo', dir = one }
               assert(package.loaded.demo)
               ned.pkg.add { 'demo', dir = two }
             end}",
        ),
        (
            "two/lua/demo.lua",
            "return {setup = function()
               visits = visits .. '2'
               ned.pkg.add { 'demo', dir = one }
             end}",
        ),
    ]);
    let (one, two) = (h.path("one"), h.path("two"));
    config(
        &mut h,
        "init.lua",
        format!("one, two = {one:?}, {two:?}\nned.pkg.add {{ 'demo', dir = one }}"),
    );
    h.settle();
    assert_eq!(lua(&mut h, "visits"), "12");
    assert_eq!(state_of(&mut h, "demo"), "loaded");
    rollback(&mut h, "init.lua");
    assert_eq!(state_of(&mut h, "demo"), "nil");
}

#[test]
fn a_mode_keeps_its_language_when_another_unit_defines_it_again() {
    let mut h = harness();
    config(
        &mut h,
        "language",
        "ned.language.define('sample', {files = {'*.before'}})".to_owned(),
    );
    config(
        &mut h,
        "mode",
        "ned.mode.define_major('other', {language = 'sample'}) ned.mode.set('other')".to_owned(),
    );
    assert_eq!(lua(&mut h, "ned.language.of()"), "sample");
    rollback(&mut h, "language");
    assert_eq!(lua(&mut h, "ned.language.of()"), "nil");
    config(
        &mut h,
        "language",
        "ned.language.define('sample', {files = {'*.after'}})".to_owned(),
    );
    assert_eq!(lua(&mut h, "ned.language.of()"), "sample");
    h.core()
        .read(|r| {
            let modes = &r.editor().reg.modes;
            let mode = modes.get(modes.id("other").expect("mode")).expect("definition");
            assert_eq!(&*mode.detect.files[0], "*.after");
        })
        .expect("free");
}

#[test]
fn a_recipe_only_shadows_the_builtin_while_its_major_mode_is_live() {
    use ned_core::session::recipe::{self, Saver};

    let mut h = harness();
    config(
        &mut h,
        "init.lua",
        "ned.session.recipe('scratch', { save = print, restore = print })".into(),
    );
    let builtin = |h: &Harness| {
        h.core()
            .read(|r| {
                let ed = r.editor();
                let scratch = ed.buffers.find("scratch", "scratch").expect("scratch");
                let save = recipe::recipe_for(ed, scratch).expect("save");
                let restore = recipe::by_kind(ed, "scratch").expect("restore");
                matches!(save.save, Saver::Rust(_)) && matches!(restore.save, Saver::Rust(_))
            })
            .expect("free")
    };
    let report = h
        .run("provider", |core| async move {
            unit::run_source(
                &core,
                "local.lua",
                b"ned.mode.define_major('scratch', {}) error('broken package')",
                &UnitOptions::evaluation(),
            )
        })
        .expect("provider ran");
    assert!(!report.ok());
    assert!(report.lines().join("\n").contains("broken package"));
    assert!(builtin(&h));
    config(&mut h, "minor", "ned.mode.define_minor('scratch', {})".into());
    assert!(builtin(&h));
}

#[test]
fn a_failed_scan_or_bad_manifest_keeps_the_last_good_pack() {
    use ned_platform::fs::ops;
    let manifest = "demo/languages/reloadable/language.toml";
    let mut h = harness_with(&[
        ("demo/lua/demo.lua", "return {}"),
        (manifest, "files = ['*.goodpack']"),
        ("demo/languages/peer/language.toml", "files = ['*.peerpack']"),
    ]);
    add(&mut h, "demo");
    let check = |h: &mut Harness| {
        h.keys("M-x pkg.reload RET demo RET").settle();
        assert_eq!(lua(h, "ned.language.detect('x.goodpack')"), "reloadable");
        assert_ne!(lua(h, "ned.help.describe('mode', 'reloadable')"), "nil");
    };
    let dir = h.path("demo/languages");
    let saved = h.path("demo/saved");
    ops::rename(&dir, &saved).expect("save packs");
    h.fixture().write("demo/languages", "").expect("block the scan");
    check(&mut h);
    ops::remove_file(&dir).expect("unblock");
    ops::rename(&saved, &dir).expect("restore packs");
    h.fixture().write(manifest, "files = [").expect("break manifest");
    ops::remove_file(&h.path("demo/languages/peer/language.toml")).expect("remove peer");
    check(&mut h);
    assert_eq!(lua(&mut h, "ned.language.get('peer')"), "nil");
}

#[test]
fn a_package_can_transfer_a_mode_between_replaced_packs() {
    let a = "demo/languages/alpha/language.toml";
    let b = "demo/languages/beta/language.toml";
    let first = "files = ['*.apack']\n[mode]\nname = 'first-mode'";
    let second = "files = ['*.bpack']\n[mode]\nname = 'second-mode'";
    let mut h = harness_with(&[("demo/lua/demo.lua", "return {}"), (a, first), (b, second)]);
    config(
        &mut h,
        "defaults",
        "ned.mode.opt('first-mode').editing.tab_width = 7".into(),
    );
    add(&mut h, "demo");
    assert_eq!(lua(&mut h, "ned.mode.opt('first-mode').editing.tab_width"), "7");
    h.fixture().write(a, second).expect("alpha takes second");
    h.fixture().write(b, first).expect("beta takes first");
    h.keys("M-x pkg.reload RET demo RET").settle();
    config(&mut h, "select", "ned.mode.set('first-mode')".into());
    assert_eq!(lua(&mut h, "ned.language.of()"), "beta");
    config(&mut h, "other", "ned.mode.set('second-mode')".into());
    assert_eq!(lua(&mut h, "ned.language.of()"), "alpha");

    // Rejecting alpha's new name leaves its old one unavailable to beta.
    h.fixture()
        .write(a, "files = ['*.bpack']\n[mode]\nname = 'page'")
        .expect("reserved name");
    h.fixture().write(b, second).expect("request alpha's mode");
    h.keys("M-x pkg.reload RET demo RET").settle();
    assert_eq!(lua(&mut h, "ned.language.detect('x.apack')"), "beta");
    config(&mut h, "still-first", "ned.mode.set('first-mode')".into());
    assert_eq!(lua(&mut h, "ned.language.of()"), "beta");
}

#[test]
fn a_renamed_language_can_take_over_its_mode() {
    let mut h = harness_with(&[
        ("demo/lua/demo.lua", "return {}"),
        (
            "demo/languages/earlier/language.toml",
            "files = ['*.movingpack']\n[mode]\nname = 'movingpack'",
        ),
    ]);
    add(&mut h, "demo");
    ned_platform::fs::ops::rename(&h.path("demo/languages/earlier"), &h.path("demo/languages/later"))
        .expect("rename language");
    h.keys("M-x pkg.reload RET demo RET").settle();
    assert_eq!(lua(&mut h, "ned.language.get('earlier')"), "nil");
    config(&mut h, "select", "ned.mode.set('movingpack')".to_owned());
    assert_eq!(lua(&mut h, "ned.language.of()"), "later");
}

#[test]
fn package_help_groups_the_language_and_mode_with_the_package() {
    let mut h = harness_with(&[
        ("demo/lua/demo.lua", "return {}"),
        ("demo/languages/helppack/language.toml", "files = ['*.helppack']"),
    ]);
    add(&mut h, "demo");
    for command in ["help.packages", "startup.report"] {
        h.keys(&format!("M-x {command} RET")).settle();
        let page = lua(&mut h, "ned.buffer.get('Help'):text()");
        let units = page
            .rsplit("The load units open now: ")
            .next()
            .expect("unit list");
        assert_eq!(units.matches("pkg:demo").count(), 1, "{page}");
        assert!(!page.contains("languages: demo") && !page.contains("language mode: helppack"));
    }
    h.keys("M-x help.describe_package RET")
        .type_text("pkg:demo")
        .keys("RET")
        .settle();
    let page = lua(&mut h, "ned.buffer.get('Help'):text()");
    assert!(page.contains("helppack"), "{page}");
}

#[test]
fn pack_reload_and_rollback_withdraw_only_the_removed_languages() {
    let pack = "display_name = 'Sample'\nfiles = ['*.samplepack']\n";
    let shared = "display_name = 'Shared'\nfiles = ['*.sharedpack']\n";
    let mut h = harness_with(&[
        ("first/lua/first.lua", "return {}"),
        ("first/languages/samplepack/language.toml", pack),
        ("first/languages/sharedpack/language.toml", shared),
        ("second/languages/sharedpack/language.toml", shared),
    ]);
    add(&mut h, "first");
    let mode = |h: &Harness, name: &str| h.core().read(|r| r.editor().reg.modes.id(name)).expect("modes");
    let remove = |h: &mut Harness, name: &str| {
        ned_platform::fs::ops::remove_file(&h.path(&format!("first/languages/{name}/language.toml")))
            .expect("remove language");
        h.keys("M-x pkg.reload RET first RET").settle();
    };
    let original = mode(&h, "sharedpack").expect("shared mode");
    assert_eq!(lua(&mut h, "ned.language.detect('a.samplepack')"), "samplepack");
    remove(&mut h, "samplepack");
    assert_eq!(lua(&mut h, "ned.language.get('samplepack')"), "nil");
    assert_eq!(lua(&mut h, "ned.language.detect('a.samplepack')"), "nil");
    assert!(mode(&h, "samplepack").is_none());
    assert_eq!(mode(&h, "sharedpack"), Some(original));

    let second = h.path("second");
    config(
        &mut h,
        "other",
        format!("ned.pkg.add {{ 'file:' .. {second:?} }}"),
    );
    h.settle();
    remove(&mut h, "sharedpack");
    assert_eq!(lua(&mut h, "ned.language.detect('a.sharedpack')"), "sharedpack");
    assert_eq!(mode(&h, "sharedpack"), Some(original));
    rollback(&mut h, "other");
    assert_eq!(lua(&mut h, "ned.language.get('sharedpack')"), "nil");
    assert!(mode(&h, "sharedpack").is_none());
}

#[test]
fn local_stores_are_private_even_when_another_unit_has_the_same_name() {
    let module = "local pname = ... local doc = ned.store.document('prefs') assert(doc:get()==nil or doc:get()==pname) doc:set(pname) return {}";
    let mut h = harness_with(&[("one/lua/one.lua", module), ("two/lua/two.lua", module)]);
    config(
        &mut h,
        "pkg:one",
        "ned.env.set('LUA_OTHER', 'kept') ned.store.document('prefs'):set('mine')".into(),
    );
    for name in ["one", "two"] {
        add(&mut h, name);
        assert_eq!(state_of(&mut h, name), "loaded");
    }
    h.keys("M-x pkg.reload RET one RET");
    h.settle();
    assert_eq!(state_of(&mut h, "one"), "loaded");
    assert_eq!(lua(&mut h, "ned.env.get('LUA_OTHER')"), "kept");
    assert_eq!(lua(&mut h, "ned.store.document('prefs'):get()"), "mine");
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "the test prepares the package's saved document"
)]
fn package_setup_reads_documents_before_background_replay() {
    let services = ServiceOverrides {
        store: Some(std::sync::Arc::new(|ctx| {
            let dir = ctx.dirs.state().to_path_buf();
            std::fs::create_dir_all(dir.join("pkg/one")).expect("package directory");
            std::fs::write(
                dir.join("pkg/one/prefs.json"),
                r#"{"format":"ned.lua_document","version":1,"lua_version":1,
                    "writer_id":"1","session":"old","sequence":1,"value":{"a":1}}"#,
            )
            .expect("preferences");
            ned_store::StoreService::open(ned_store::StoreConfig {
                dir,
                cpu: ctx.cpu.clone(),
                clock: std::sync::Arc::clone(ctx.clock),
                rt: ctx.rt.clone(),
            })
        })),
        ..Default::default()
    };
    let module = r#"
        local doc = ned.store.document("prefs")
        assert(doc:get().a == 1)
        assert(ned.store.document("missing"):get() == nil)
        return {}
    "#;
    let mut h = harness_on(&[("one/lua/one.lua", module)], services);
    add(&mut h, "one");
    assert_eq!(state_of(&mut h, "one"), "loaded");
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "the test checks the checkout and its receipt on disk"
)]
fn clean_leaves_another_editors_build_alone() {
    let mut h = harness();
    let dirs = h.isolation().dirs();
    let checkout = dirs.data().join("packages/demo");
    let receipt = dirs.data().join("package-receipts/demo");
    std::fs::create_dir_all(&checkout).expect("checkout");
    std::fs::create_dir_all(dirs.data().join("package-receipts")).expect("receipts");
    std::fs::write(&receipt, "built").expect("receipt");
    h.keys("M-x pkg.clean RET");
    let other = ned_store::config::lock_checkouts(&h.isolation().dirs().data().join("packages"))
        .expect("another profile starts building while the question is open");
    h.keys("y");
    assert!(checkout.exists() && receipt.exists());
    drop(other);
    h.keys("M-x pkg.clean RET").keys("y");
    assert!(!checkout.exists() && !receipt.exists());
}

#[test]
fn a_mode_setup_writes_to_its_packages_store() {
    let module = r#"
        local prefs = ned.store.document("prefs")
        ned.mode.define_major("applog", {
          files = { "*.applog" },
          setup = function(buf)
            ned.store.document("prefs"):set("plugin")
            ned.mode.minor("personal", true, buf)
            saved = prefs:get()
            ned.store.document("prefs"):set("after")
            restored = prefs:get()
          end,
        })
        return {}
    "#;
    let mut h = harness_with(&[("one/lua/one.lua", module), ("run.applog", "line\n")]);
    config(
        &mut h,
        "init.lua",
        r#"
        ned.store.document("prefs"):set("mine")
        ned.mode.define_minor("personal", {
          enable = function()
            local prefs = ned.store.document("prefs")
            prefs:set(prefs:get() .. "!")
          end,
        })
        "#
        .into(),
    );
    add(&mut h, "one");
    h.keys("C-x C-f").type_text("run.applog").keys("RET").settle();
    assert_eq!(lua(&mut h, "ned.store.document('prefs'):get()"), "mine!");
    assert_eq!(lua(&mut h, "saved"), "plugin");
    assert_eq!(lua(&mut h, "restored"), "after");
    config(
        &mut h,
        "activate.lua",
        r#"ned.config.eval([[ned.mode.set("applog", ned.buffer.create { name = "other" })]])"#.into(),
    );
    assert_eq!(lua(&mut h, "ned.store.document('prefs'):get()"), "mine!!");
    assert_eq!(lua(&mut h, "saved"), "plugin");
    assert_eq!(lua(&mut h, "restored"), "after");
}

#[test]
fn package_commands_reopen_their_own_stores_across_yields() {
    let module = r#"
        local name = ...
        ned.store.document("prefs"):set(name)
        ned.store.journal("events"):append(name)
        ned.command.define(name .. ".save", {
          doc = "Save preferences.",
          run = function()
            local before = ned.store.document("prefs"):get()
            ned.sleep(1)
            local prefs = ned.store.document("prefs")
            local journal = ned.store.journal("events")
            journal:append("saved")
            _G[name] = before .. "/" .. prefs:get() .. "/" .. table.concat(journal:records(), ",")
            prefs:set(name .. " saved")
          end,
        })
        return {}
    "#;
    let mut h = harness_with(&[("one/lua/one.lua", module), ("two/lua/two.lua", module)]);
    config(
        &mut h,
        "init.lua",
        "ned.store.document('prefs'):set('mine') ned.store.journal('events'):append('user')".into(),
    );
    for name in ["one", "two"] {
        add(&mut h, name);
        h.keys(&format!("M-x {name}.save RET"));
        h.settle();
        assert_eq!(lua(&mut h, name), format!("{name}/{name}/{name},saved"));
    }
    assert_eq!(lua(&mut h, "ned.store.document('prefs'):get()"), "mine");
    assert_eq!(
        lua(&mut h, "table.concat(ned.store.journal('events'):records(), ',')"),
        "user"
    );
}

#[test]
fn an_unloaded_command_cannot_resume_in_the_user_store() {
    let module = r#"
        ned.command.define("one.save", {doc="Save preferences.", run=function()
            started = true
            ned.sleep(10)
            wrote = pcall(function() ned.store.document("prefs"):set("one") end)
        end})
        return {}
    "#;
    let mut h = harness_with(&[("one/lua/one.lua", module)]);
    add(&mut h, "one");
    h.keys("M-x one.save RET");
    assert_eq!(lua(&mut h, "started"), "true");
    add(&mut h, "one");
    h.settle();
    assert_eq!(lua(&mut h, "wrote"), "false");
    assert_eq!(lua(&mut h, "ned.store.document('prefs'):get()"), "nil");
}

#[test]
fn invalid_add_does_not_replace_a_package_or_publish_a_dependency() {
    let mut h = harness();
    add(&mut h, "lazy");
    let root = h.path("other");
    config(
        &mut h,
        "bad",
        format!(
            r#"
        local before = package.path
        assert(not pcall(ned.pkg.add,{{'lazy',dir={root:?},config=1}}))
        assert(package.path==before and ned.pkg.get("lazy").state=="lazy")
        assert(not pcall(ned.pkg.add,{{'file:bad',deps={{'file:newdep'}},config=1}}))
        assert(ned.pkg.get("newdep")==nil)
        for _,ch in ipairs{{";","?"}} do
            assert(not pcall(ned.pkg.add,{{"bad",dir={root:?}..ch}}))
            assert(not pcall(ned.pkg.add,{{"file:"..{root:?}..ch,name="bad"}}))
        end
        local ok,err=pcall(ned.pkg.add,{{"file:bad",name=".demo"}})
        assert(not ok and tostring(err):find("leading dot"))
        assert(package.path==before)
    "#
        ),
    );
}

/// Pause one real file operation after it has obtained its result.
mod suspended {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use futures_util::future::BoxFuture;
    use ned_base::CancelToken;
    use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};

    use super::*;

    #[derive(Clone, Default)]
    pub(super) struct Gate(Arc<Mutex<Option<(PathBuf, CancelToken)>>>);

    impl Gate {
        pub(super) fn hold(&self, path: PathBuf) -> CancelToken {
            let release = CancelToken::detached();
            *self.0.lock().expect("gate") = Some((path, release.clone()));
            release
        }

        pub(super) fn held(&self) -> bool {
            self.0.lock().expect("gate").is_none()
        }

        pub(super) fn services(&self) -> ServiceOverrides {
            let gate = self.clone();
            ServiceOverrides {
                vfs: Some(Arc::new(move |inner| Arc::new(Disk(inner, gate.clone())))),
                ..Default::default()
            }
        }

        fn wait<'a, T: Send + 'a>(&self, path: &Path, read: BoxFuture<'a, T>) -> BoxFuture<'a, T> {
            let mut gate = self.0.lock().expect("gate");
            let Some((_, release)) = gate.take_if(|(target, _)| target == path) else {
                return read;
            };
            Box::pin(async move {
                let result = read.await;
                release.cancelled().await;
                result
            })
        }
    }

    struct Disk(Arc<dyn Vfs>, Gate);

    impl Vfs for Disk {
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.1.wait(path, self.0.read(path))
        }
        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            self.1.wait(path, self.0.stat(path))
        }
        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.1.wait(path, self.0.list_dir(path))
        }
        fn save(
            &self,
            path: &Path,
            data: Bytes,
            request: &SaveRequest,
        ) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.0.save(path, data, request)
        }
    }

    fn editor() -> (Harness, Gate) {
        let gate = Gate::default();
        let h = Harness::new(HarnessOpts {
            files: vec![("demo/lua/gone.lua".into(), "return 42".into())],
            services: gate.services(),
            ..Default::default()
        })
        .expect("editor");
        (h, gate)
    }

    #[test]
    fn a_disabled_replacement_wins_over_inspection_manifest_and_refresh() {
        for path in ["demo", "demo/ned-plugin.toml", "demo/lua"] {
            let (mut h, gate) = editor();
            let dir = h.path("demo");
            let release = gate.hold(h.path(path));
            config(&mut h, "init.lua", format!("ned.pkg.add{{'file:'..{dir:?}}}"));
            assert!(gate.held(), "{path}");
            config(
                &mut h,
                "replace",
                format!("ned.pkg.add{{'file:'..{dir:?}, enabled=false, config=function() ran=true end}}"),
            );
            release.cancel();
            h.settle();
            assert_eq!(state_of(&mut h, "demo"), "disabled", "{path}");
            assert_eq!(lua(&mut h, "ran"), "nil");
            assert_eq!(lua(&mut h, "pcall(require, 'gone')"), "false");
        }
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test creates unused checkouts and checks which were removed"
    )]
    fn clean_skips_a_checkout_still_being_inspected() {
        let (mut h, gate) = editor();
        let packages = h.isolation().dirs().data().join("packages");
        let busy = packages.join("busy");
        let idle = packages.join("idle");
        std::fs::create_dir_all(&busy).expect("busy checkout");
        std::fs::create_dir_all(&idle).expect("idle checkout");
        let release = gate.hold(busy.join("ned-plugin.toml"));
        config(
            &mut h,
            "init.lua",
            format!("ned.pkg.add{{'file:'..{busy:?}, name='dev'}}"),
        );
        assert!(gate.held());
        // The old directory is now unused, but its manifest read is still in flight.
        config(
            &mut h,
            "replace",
            "ned.pkg.add{'file:elsewhere', name='dev', enabled=false}".into(),
        );
        h.keys("M-x pkg.clean RET").keys("y");
        assert!(!idle.exists(), "the free checkout should be removed");
        assert!(busy.exists(), "the loader still holds the checkout");
        release.cancel();
        h.settle();
        h.keys("M-x pkg.clean RET").keys("y");
        assert!(!busy.exists(), "clean can remove it after the loader finishes");
    }

    #[test]
    fn configuration_cannot_publish_its_unit_over_a_replacement() {
        let (mut h, _) = editor();
        let dir = h.path("demo");
        config(
            &mut h,
            "init.lua",
            format!(
                r#"
            ned.pkg.add{{'file:'..{dir:?}, config=function()
              ned.command.define('demo.old', {{doc='Old command.', run=function() end}})
              ned.pkg.add{{'file:'..{dir:?}, enabled=false}}
            end}}
        "#
            ),
        );
        assert_eq!(state_of(&mut h, "demo"), "disabled");
        assert_eq!(lua(&mut h, "ned.command.describe('demo.old')"), "nil");
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test removes a module between revisions"
    )]
    fn requiring_a_removed_module_during_refresh_cannot_keep_it_loaded() {
        let (mut h, gate) = editor();
        let dir = h.path("demo");
        config(&mut h, "init.lua", format!("ned.pkg.add{{'file:'..{dir:?}}}"));
        std::fs::remove_file(dir.join("lua/gone.lua")).expect("remove module");
        let release = gate.hold(dir.join("lua"));
        h.keys("M-x pkg.reload RET demo RET");
        assert!(gate.held());
        assert_eq!(lua(&mut h, "require('gone')"), "42");
        release.cancel();
        h.settle();
        assert_eq!(lua(&mut h, "package.loaded.gone"), "nil");
        assert_eq!(lua(&mut h, "pcall(require, 'gone')"), "false");
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test changes a module during a read"
    )]
    fn an_outstanding_module_read_cannot_republish_the_old_source() {
        let (mut h, gate) = editor();
        let dir = h.path("demo");
        config(&mut h, "init.lua", format!("ned.pkg.add{{'file:'..{dir:?}}}"));
        let path = dir.join("lua/late.lua");
        std::fs::write(&path, "return 1").expect("new module");
        let release = gate.hold(path.clone());
        config(
            &mut h,
            "task",
            "reading = ned.spawn(function() result = require('late') end)".into(),
        );
        assert!(gate.held());
        std::fs::write(path, "return 2").expect("changed module");
        h.keys("M-x pkg.reload RET demo RET");
        h.settle();
        release.cancel();
        h.settle();
        assert_eq!(lua(&mut h, "result"), "2");
        assert_eq!(lua(&mut h, "require('late')"), "2");
    }
}

mod first_use {
    use super::suspended::Gate;
    use super::*;

    /// A `file:` source uses the git loader.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Loader {
        Local,
        File,
    }

    const LOADERS: [Loader; 2] = [Loader::Local, Loader::File];

    const COMMANDS: &str = r#"
        for _, name in ipairs { "pack.hi", "pack.other" } do
          ned.command.define(name, { doc = "Log it.", run = function(cx) note(name .. ":" .. cx.prefix) end })
        end
    "#;

    const KEY: &str = "keys = [\"C-c h\"]";

    fn unadded(lazy: &str, setup: &str, services: ServiceOverrides) -> Harness {
        let mut h = harness_on(
            &[
                (
                    "pack/ned-plugin.toml",
                    &format!("name = \"pack\"\n[lazy]\n{lazy}\n"),
                ),
                (
                    "pack/lua/pack/init.lua",
                    &format!("local M = {{}}\nfunction M.setup()\n{setup}\nend\nreturn M\n"),
                ),
            ],
            services,
        );
        config(
            &mut h,
            "user",
            r#"
              log = {}
              function note(what) log[#log + 1] = what end
              ned.command.define("old.run", { doc = "Log it.", run = function() note("old.run") end })
            "#
            .to_owned(),
        );
        h
    }

    fn add_pack(h: &mut Harness, loader: Loader) {
        let dir = h.path("pack");
        let spec = match loader {
            Loader::Local => format!("{{ 'pack', dir = {dir:?} }}"),
            Loader::File => {
                format!("{{ 'file:'..{dir:?}, config = function() require('pack').setup() end }}")
            }
        };
        config(h, "init.lua", format!("ned.pkg.add {spec}"));
        h.settle();
        assert_eq!(state_of(h, "pack"), "lazy", "{loader:?}: {}", messages(h));
    }

    fn editor(loader: Loader, lazy: &str, setup: &str) -> Harness {
        let mut h = unadded(lazy, setup, ServiceOverrides::default());
        add_pack(&mut h, loader);
        h
    }

    fn gated(lazy: &str, setup: &str) -> (Harness, Gate) {
        let gate = Gate::default();
        let mut h = unadded(lazy, setup, gate.services());
        add_pack(&mut h, Loader::Local);
        (h, gate)
    }

    fn hold(h: &Harness, gate: &Gate) -> ned_base::CancelToken {
        gate.hold(h.path("pack/lua"))
    }

    fn messages(h: &mut Harness) -> String {
        lua(h, "ned.buffer.get('Messages'):text()")
    }

    /// What was logged since the last call.
    fn log(h: &mut Harness) -> String {
        let logged = lua(h, "table.concat(log, ' ')");
        config(h, "forget", "log = {}".to_owned());
        logged
    }

    fn selection(h: &Harness) -> (usize, Option<usize>) {
        h.core()
            .read(|r| {
                let ed = r.editor();
                let view = ed
                    .focused_view(ed.focused_frame().expect("a frame"))
                    .expect("a window");
                let sel = ed.views[view].sels.primary();
                (sel.head, sel.mark)
            })
            .expect("free")
    }

    fn last_command(h: &Harness) -> String {
        h.core()
            .read(|r| {
                let ed = r.editor();
                let last = ed.cmdloop.outside.last_command.expect("a command");
                ed.reg.commands.name_of(last).expect("its name").to_string()
            })
            .expect("free")
    }

    fn text(h: &mut Harness) -> String {
        lua(h, "ned.buffer.current():text()")
    }

    struct Press {
        lazy: &'static str,
        setup: &'static str,
        user: &'static str,
        text: &'static str,
        /// The keys, ` | ` where the editor gets quiet between them.
        keys: &'static str,
        shows: &'static str,
    }

    fn outcome(press: &Press, loader: Loader, loaded: bool) -> String {
        let lazy = match press.lazy.strip_prefix("commands = [") {
            Some(rest) => format!("commands = [\"pack.now\", {rest}"),
            None => format!("{}\ncommands = [\"pack.now\"]", press.lazy),
        };
        let now = "ned.command.define('pack.now', { doc = 'Nothing.', run = function() end })";
        let setup = format!("{COMMANDS} {now} {}", press.setup);
        let mut h = unadded(&lazy, &setup, ServiceOverrides::default());
        config(&mut h, "own", press.user.to_owned());
        add_pack(&mut h, loader);
        if loaded {
            config(
                &mut h,
                "now",
                "ned.spawn(function() ned.command.run('pack.now') end)".to_owned(),
            );
            h.settle();
            assert_eq!(state_of(&mut h, "pack"), "loaded");
        }
        // Preloading must not change the last command.
        h.keys("C-a").type_text(press.text);
        for keys in press.keys.split(" | ") {
            h.keys(keys).settle();
        }
        assert_eq!(
            state_of(&mut h, "pack"),
            "loaded",
            "{}: {}",
            press.keys,
            messages(&mut h)
        );
        let (head, mark) = selection(&h);
        let prompts = h.core().read(|r| r.editor().prompts.len()).expect("free");
        let kill = lua(&mut h, "(ned.kill.get())");
        // The rest of a file prompt's input names the test's own directory.
        let text = lua(&mut h, "ned.buffer.current():text():match('[^/]*$')");
        let head = if prompts == 0 { head } else { 0 };
        format!(
            "ran [{}] text [{text}] at {head} {mark:?} windows {} prompts {prompts} last {} kill [{kill}] echo {:?}",
            log(&mut h),
            lua(&mut h, "#ned.window.list()"),
            last_command(&h),
            h.echo(),
        )
    }

    #[test]
    fn a_first_press_does_what_a_press_on_the_loaded_package_does() {
        const HI: &str = "ned.keymap.set('global', 'C-c h', 'pack.hi')";
        const OLD: &str = "ned.keymap.set('global', 'C-c h', 'old.run')";
        const QUERY: &str = "ned.keymap.set('global', 'C-c q', 'replace.query')";
        const FALLBACK: &str = "ned.opt.keys.fallbacks = { ['C-i'] = 'TAB' }";
        const REPEAT: &str = "ned.keymap.set('global', 'C-c o', 'old.run') ned.keymap.set('global', 'C-c r', 'command.repeat')";
        const SNIPPET: &str =
            "ned.command.define('pack.snippet', { doc = 'Insert it.', each = function(_, sel) sel:insert('!') end })
             ned.keymap.set('global', 'C-c h', 'pack.snippet')";
        let press = |lazy, setup, user, text, keys, shows| Press {
            lazy,
            setup,
            user,
            text,
            keys,
            shows,
        };
        let presses = [
            press(KEY, "ned.keymap.set('global', '<remap> <old.run>', 'pack.hi')", OLD, "", "C-c h", "ran [pack.hi:1]"),
            press(
                "keys = [\"S-<f5>\"]",
                "ned.keymap.set('global', '<f5>', 'move.right')",
                "",
                "abc",
                "C-a S-<f5>",
                "at 1 Some(0)",
            ),
            press(
                "keys = [\"TAB x\"]",
                "ned.keymap.set('global', 'C-i x', 'pack.hi') ned.keymap.set('global', 'TAB x', 'pack.other')",
                FALLBACK,
                "",
                "C-i x",
                "ran [pack.hi:1]",
            ),
            press(
                KEY,
                "ned.keymap.set('global', 'C-c h', 'pack.hi')
                 ned.keymap.set('global', '<remap> <pack.hi>', { cmd = 'pack.other', when = function() return true end })",
                "",
                "",
                "C-c h",
                "ran [pack.other:1]",
            ),
            press(
                KEY,
                "ned.keymap.set('global', 'C-c h',
                   { cmd = 'edit.kill_word', when = function(ctx) return ctx.prefix == nil end })",
                "",
                "one two",
                "C-a C-u C-c h",
                "text [one two]",
            ),
            press(
                KEY,
                "ned.keymap.set('global', 'C-c h', { cmd = 'edit.kill_word', prefix = -1 })",
                "",
                "one two three four",
                "C-u 2 C-c h C-c h",
                "text [one ] at 4 None windows 1 prompts 0 last edit.kill_word kill [two three four]",
            ),
            press(KEY, HI, REPEAT, "", "C-c o C-u 3 C-c h C-c r", "ran [old.run pack.hi:3 pack.hi:3]"),
            press(
                "commands = [\"pack.snippet\"]",
                SNIPPET,
                "ned.keymap.set('global', 'C-c h', 'pack.snippet')",
                "",
                "C-x C-f C-c h C-c h",
                "text [!!]",
            ),
            // The key ends a search at its match first.
            press(KEY, HI, "", "a b a", "C-a C-s b C-c h", "ran [pack.hi:1] text [a b a] at 3"),
            // Query replace looks up the key itself before handing it back.
            press(KEY, HI, QUERY, "a a", "C-a C-c q a RET b RET | C-c h", "ran [pack.hi:1] text [a a]"),
            // With tab-only completion the popup hands Return back to the keymap.
            press(
                "keys = [\"RET\"]",
                "ned.keymap.set('global', 'RET', 'pack.hi')",
                "ned.opt.completion.keys = 'tab_only' ned.keymap.set('global', 'C-f', 'complete.at_point')",
                "format forest for",
                "C-f | RET",
                "ran [pack.hi:1] text [format forest for]",
            ),
        ];
        for (i, press) in presses.iter().enumerate() {
            let loader = LOADERS[i % 2];
            let first = outcome(press, loader, false);
            assert!(first.contains(press.shows), "{loader:?} {}: {first}", press.keys);
            assert_eq!(first, outcome(press, loader, true), "{loader:?} {}", press.keys);
        }
    }

    #[test]
    fn quit_ends_a_key_at_once_and_the_load_goes_on() {
        let (mut h, gate) = gated(
            KEY,
            &format!("{COMMANDS} ned.keymap.set('global', 'C-c h', 'pack.hi')"),
        );
        let release = hold(&h, &gate);
        h.keys("C-c h");
        assert!(gate.held());
        h.interrupt();
        h.type_text("x");
        assert_eq!(text(&mut h), "x", "the keys are free again");
        assert_eq!(state_of(&mut h, "pack"), "loading");
        release.cancel();
        h.settle();
        assert_eq!(state_of(&mut h, "pack"), "loaded");
        assert_eq!(log(&mut h), "", "the cancelled press runs nothing");
        h.keys("C-c h");
        assert_eq!(log(&mut h), "pack.hi:1");
    }

    #[test]
    fn a_key_runs_nothing_after_a_prompt_took_input_during_the_load() {
        let (mut h, gate) = gated(
            KEY,
            &format!("{COMMANDS} ned.keymap.set('global', 'C-c h', 'pack.hi')"),
        );
        let release = hold(&h, &gate);
        h.keys("C-u 3 C-c h");
        assert!(gate.held());
        config(
            &mut h,
            "asks",
            "ned.spawn(function() note(ned.prompt.text('Token: ')) end)".to_owned(),
        );
        h.advance(std::time::Duration::from_secs(1)).keys("a b RET");
        assert_eq!(
            log(&mut h),
            "ab",
            "the prompt gets the keys, without the key's prefix"
        );
        release.cancel();
        h.settle();
        assert_eq!(state_of(&mut h, "pack"), "loaded");
        assert_eq!(log(&mut h), "");
        h.type_text("x");
        assert_eq!(text(&mut h), "x", "nor does the next key get it");
    }

    #[test]
    fn a_key_runs_nothing_once_its_window_shows_another_buffer() {
        let bind = "ned.keymap.set('global', 'C-c h', 'edit.kill_word')";
        let show = "local b = ned.buffer.create { name = 'other' } b:insert(0, 'one two')
             ned.window.list()[1]:set_buffer(b)";
        let other = |h: &mut Harness| lua(h, "ned.buffer.get('other'):text()");

        let (mut h, gate) = gated(KEY, bind);
        let release = hold(&h, &gate);
        h.keys("C-c h");
        assert!(gate.held());
        config(&mut h, "switch", show.to_owned());
        release.cancel();
        h.settle();
        assert_eq!(state_of(&mut h, "pack"), "loaded");
        assert_eq!(other(&mut h), "one two");
        h.keys("C-c h");
        assert_eq!(other(&mut h), " two", "the next press is for the new buffer");

        // Setup itself can switch buffers before the waiting key runs.
        for loader in LOADERS {
            let mut h = editor(loader, KEY, &format!("{bind} {show}"));
            h.keys("C-c h").settle();
            assert_eq!(other(&mut h), "one two", "{loader:?}");
        }

        // A launcher runs in the window its prompt belongs to.
        let (mut h, gate) = gated(KEY, "ned.keymap.set('global', 'C-c h', 'window.split_below')");
        h.keys("C-x C-f");
        let release = hold(&h, &gate);
        h.keys("C-c h");
        assert!(gate.held());
        config(&mut h, "switch", show.to_owned());
        release.cancel();
        h.settle();
        assert_eq!(lua(&mut h, "#ned.window.list()"), "1");
    }

    /// Masked edits must neither trigger a load nor enter the replay queue during one.
    #[test]
    fn a_package_lazy_on_edits_never_sees_a_password() {
        let edits = "events = [\"buffer.changed\"]";
        let hears = "ned.on('buffer.changed', function(ev)
              for i = 1, ev.changes:count() do note(ev.changes:text(i)) end
            end)";
        let ask = |h: &mut Harness| {
            let source =
                "ned.spawn(function() note(#ned.prompt.text { prompt = 'Password: ', masked = true }) end)";
            config(h, "ask", source.to_owned());
            h.type_text("qz").settle().type_text("q").keys("RET").settle();
        };
        for loader in LOADERS {
            let mut h = editor(loader, edits, hears);
            ask(&mut h);
            h.type_text("1").settle();
            assert_eq!(state_of(&mut h, "pack"), "loaded", "{loader:?}");
            let heard = log(&mut h);
            assert!(heard.contains('3') && heard.contains('1'), "{loader:?}: {heard}");
            assert!(!heard.contains(['q', 'z']), "{loader:?}: {heard}");
        }

        let (mut h, gate) = gated(edits, hears);
        let release = hold(&h, &gate);
        h.type_text("1").settle();
        assert!(gate.held());
        ask(&mut h);
        release.cancel();
        h.settle();
        let heard = log(&mut h);
        assert!(heard.contains('3') && heard.contains('1'), "{heard}");
        assert!(!heard.contains(['q', 'z']), "{heard}");
    }

    #[test]
    fn a_panic_in_the_load_frees_the_key_that_waits() {
        for loader in LOADERS {
            let mut h = unadded(
                KEY,
                &format!(
                    "if broken then ned.__test.panic('a bug in Rust') end {COMMANDS}
                     ned.keymap.set('global', 'C-c h', 'pack.hi')"
                ),
                ServiceOverrides::default(),
            );
            let vm = Vm::of(h.core()).expect("a VM");
            ned_lua::api::test::core::install_fixtures(&vm).expect("the fixtures install");
            add_pack(&mut h, loader);
            config(&mut h, "break", "broken = true".to_owned());
            h.keys("C-c h").type_text("x").settle();
            assert_eq!(text(&mut h), "x", "{loader:?}: what was typed after it goes on");
            assert_eq!(state_of(&mut h, "pack"), "failed", "{loader:?}");
            assert_eq!(log(&mut h), "");
            assert!(messages(&mut h).contains("a bug in Rust"));

            config(&mut h, "fix", "broken = false".to_owned());
            h.keys("M-x pkg.reload RET pack RET").settle();
            assert_eq!(state_of(&mut h, "pack"), "lazy", "{loader:?}: {:?}", h.echo());
            h.keys("C-c h").settle();
            assert_eq!(log(&mut h), "pack.hi:1", "{loader:?}: {:?}", h.echo());
        }
    }

    #[test]
    fn replacing_a_package_drops_the_key_that_waited_for_it() {
        let (mut h, gate) = gated(
            KEY,
            &format!("{COMMANDS} ned.keymap.set('global', 'C-c h', 'pack.hi')"),
        );
        let release = hold(&h, &gate);
        h.keys("C-c h");
        assert!(gate.held());
        config(
            &mut h,
            "reload",
            "ned.spawn(function() ned.pkg.add { 'pack', dir = ned.pkg.get('pack').dir } end)".to_owned(),
        );
        release.cancel();
        h.settle();
        assert_eq!(log(&mut h), "", "the replaced package's key is gone");
        h.keys("C-c h").settle();
        assert_eq!(log(&mut h), "pack.hi:1", "the new one works");
    }
}
