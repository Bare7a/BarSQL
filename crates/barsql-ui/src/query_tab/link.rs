use gpui_kit::component::Rope;

#[derive(PartialEq)]
pub(super) enum Disk {
    // The file's new text, while the tab has unsaved edits.
    Changed(String),
    Gone,
}

// The saved query a tab is linked to; an empty id is an unlinked tab.
pub(super) struct Link {
    pub(super) id: String,
    pub(super) baseline: String,
    // A shared file that changed or went away under the tab.
    pub(super) disk: Option<Disk>,
    dirty: bool,
}

impl Link {
    pub(super) fn new(id: String, baseline: String) -> Self {
        Self { id, baseline, disk: None, dirty: false }
    }

    pub(super) fn is_linked(&self) -> bool {
        !self.id.is_empty()
    }

    pub(super) fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub(super) fn text_changed(&mut self, text: &Rope) {
        self.dirty = self.is_linked() && *text != self.baseline.as_str();
    }

    // The file now holds `sql`.
    pub(super) fn adopt(&mut self, sql: String, text: &Rope) {
        self.baseline = sql;
        self.disk = None;
        self.text_changed(text);
    }

    pub(super) fn relink(&mut self, id: String, text: &Rope) {
        self.id = id;
        self.disk = None;
        self.text_changed(text);
    }

    pub(super) fn link(&mut self, id: String, baseline: String, text: &Rope) {
        self.baseline = baseline;
        self.relink(id, text);
    }

    // Whether it changed.
    pub(super) fn set_disk(&mut self, disk: Option<Disk>) -> bool {
        let changed = self.disk != disk;
        if changed {
            self.disk = disk;
        }
        changed
    }

    // Clears the disk state, handing back the file's new text if it had one.
    pub(super) fn take_changed(&mut self) -> Option<String> {
        match self.disk.take() {
            Some(Disk::Changed(sql)) => Some(sql),
            _ => None,
        }
    }
}
