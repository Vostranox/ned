// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Export picker results as a directory listing. File operations can change the count,
//! so omit it from the export header.

use std::rc::Rc;
use std::sync::Arc;

use ned_base::BufferId;
use ned_complete::export::{EXPORT_KIND, Export, ExportKey, Exporter, define_exporter};
use ned_complete::pickers::fd::FileSelection;
use ned_complete::session::Matching;
use ned_complete::source::Category;
use ned_core::list::header::search_header;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{CmdError, Cx};

use crate::buffer::{self, FileSet, Source, state};

/// An export includes every match. Defer path conversion to the CPU pool and
/// hold the first frame until the picker can show the populated listing.
struct ListingExporter;

impl Exporter for ListingExporter {
    fn export(&self, cx: &mut Cx<'_>, mut e: Export) -> Result<BufferId, CmdError> {
        let rows = Matching::Candidates(std::mem::take(&mut e.candidates));
        self.list(cx, e, rows)
    }

    fn export_files(&self, cx: &mut Cx<'_>, e: Export, files: FileSelection) -> Result<BufferId, CmdError> {
        self.list(cx, e, Matching::Files(files))
    }
}

impl ListingExporter {
    fn list(&self, cx: &mut Cx<'_>, e: Export, rows: Matching) -> Result<BufferId, CmdError> {
        let title: Arc<str> = Arc::from(format!("dir: {}", e.input));
        let header = search_header(&e.source, &e.input, e.place(), None);
        let source = Source::Files {
            title: Arc::clone(&title),
            files: FileSet::Picker(Arc::new(rows)),
            search: None,
            header: Some(Arc::from(header)),
        };
        let existing = cx
            .editor()
            .buffers
            .find(EXPORT_KIND, &title)
            .filter(|b| state(cx.editor(), *b).is_some());
        let buf = match existing {
            Some(buf) => {
                buffer::retarget(cx, buf, e.dir, source);
                buf
            }
            None => {
                // Visibility and popup rules depend on the picker export kind.
                let buf = buffer::create(cx, e.dir, source)?;
                if let Some(b) = cx.editor().buffers.get_mut(buf) {
                    b.props.kind = Arc::from(EXPORT_KIND);
                }
                buf
            }
        };
        buffer::hold_frame(cx, buf);
        Ok(buf)
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let exporter: Rc<dyn Exporter> = Rc::new(ListingExporter);
    define_exporter(reg, ExportKey::Category(Category::File), Rc::clone(&exporter))?;
    define_exporter(reg, ExportKey::Category(Category::Directory), exporter)
}
