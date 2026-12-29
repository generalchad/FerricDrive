//! Review saved edits by recovery ID. A path can have multiple revisions
//! and may disappear or move while the user chooses a destination.
use super::{egui, DaemonClient, RichText, BAD, GOOD, MUTED, WARN};
use crate::daemon::Conflict;
use std::path::Path;
use std::sync::mpsc::{Receiver, TryRecvError};

#[derive(Default)]
pub(super) enum Review {
    #[default]
    List,
    Edit {
        id: i64,
        destination: String,
        failed: bool,
    },
    Saving {
        id: i64,
        destination: String,
        reply: Receiver<bool>,
    },
    Saved {
        id: i64,
        destination: String,
    },
}

impl Review {
    pub(super) fn finished_export(&mut self) -> bool {
        let Self::Saving {
            id,
            destination,
            reply,
        } = self
        else {
            return false;
        };
        let success = match reply.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => false,
            Ok(saved) => saved,
        };
        let destination = std::mem::take(destination);
        *self = if success {
            Self::Saved {
                id: *id,
                destination,
            }
        } else {
            Self::Edit {
                id: *id,
                destination,
                failed: true,
            }
        };
        true
    }

    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        client: &DaemonClient,
        rows: Option<&[Conflict]>,
    ) -> bool {
        let mut close = false;
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !matches!(self, Self::Saving { .. }),
                        egui::Button::new("‹ Back"),
                    )
                    .clicked()
                {
                    if matches!(self, Self::Edit { .. }) {
                        *self = Self::List;
                    } else {
                        close = true;
                    }
                }
                ui.heading("Conflicting edits");
            });
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| self.body(ui, client, rows));
        });
        close
    }

    fn body(&mut self, ui: &mut egui::Ui, client: &DaemonClient, rows: Option<&[Conflict]>) {
        match self {
            Self::Saving { id, .. } => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("Saving local edit #{id}…"));
                });
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(150));
                return;
            }
            Self::Saved { id, destination } => {
                ui.colored_label(GOOD, format!("Saved local edit #{id}"));
                ui.label(destination.as_str());
                show_folder(ui, destination, "Show saved folder");
                ui.label("Compare the copy with OneDrive before editing. Recovery history is still available.");
                ui.separator();
            }
            _ => {}
        }
        let Some(rows) = rows else {
            ui.colored_label(
                WARN,
                "Could not refresh conflicts. Check the daemon connection.",
            );
            return;
        };
        if let Self::Edit {
            id,
            destination,
            failed,
        } = self
        {
            if *failed {
                ui.colored_label(BAD, "Save could not be confirmed. Check the destination and recovery history before retrying.");
            }
            let Some(row) = rows.iter().find(|row| row.id == Some(*id)) else {
                ui.label(
                    "This edit is no longer listed. Check odctl failed-uploads for its history.",
                );
                return;
            };
            ui.strong(format!("Local edit #{id}"));
            describe(ui, row);
            ui.label("Choose a new file outside OneDrive. Saving clears only this edit from the list and leaves OneDrive unchanged.");
            ui.add(
                egui::TextEdit::singleline(destination)
                    .hint_text("Absolute path to a new file")
                    .desired_width(f32::INFINITY),
            );
            if ui
                .add_enabled(
                    valid_destination(destination),
                    egui::Button::new("Save local copy"),
                )
                .clicked()
            {
                let reply = client.recover_upload(*id, destination.clone());
                *self = Self::Saving {
                    id: *id,
                    destination: std::mem::take(destination),
                    reply,
                };
            }
            return;
        }
        self.list(ui, rows);
    }

    fn list(&mut self, ui: &mut egui::Ui, rows: &[Conflict]) {
        if rows.is_empty() {
            ui.label("No active conflicts.");
        }
        if rows.len() == 50 {
            ui.label("Showing up to 50 conflicts. Save copies to reveal older entries.");
        }
        for row in rows {
            ui.push_id((row.id, &row.path, &row.kept), |ui| {
                self.row(ui, row);
            });
        }
    }

    fn row(&mut self, ui: &mut egui::Ui, row: &Conflict) {
        if let Some(id) = row.id {
            ui.strong(format!("Local edit #{id}"));
            describe(ui, row);
            if ui.button("Save a copy…").clicked() {
                *self = Self::Edit {
                    id,
                    destination: suggested_destination(&row.path, id),
                    failed: false,
                };
            }
        } else {
            ui.strong("Older conflict");
            describe(ui, row);
            ui.label("No recovery ID available. Check odctl failed-uploads or copy the older file manually.");
            if !row.kept.is_empty() {
                ui.label(&row.kept);
                show_folder(ui, &row.kept, "Show saved folder");
            }
        }
        ui.separator();
    }
}

fn describe(ui: &mut egui::Ui, row: &Conflict) {
    ui.label(
        RichText::new("Original OneDrive location")
            .small()
            .color(MUTED),
    );
    ui.label(&row.path);
    show_folder(ui, &row.path, "Show OneDrive folder");
    if row.kept.is_empty() {
        ui.colored_label(
            WARN,
            "No snapshot found. The local source may have changed or be unavailable.",
        );
    }
}

fn show_folder(ui: &mut egui::Ui, path: &str, label: &str) {
    if let Some(parent) = Path::new(path).parent().filter(|p| p.is_absolute()) {
        if ui.small_button(label).clicked() {
            let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
        }
    }
}

fn suggested_destination(path: &str, id: i64) -> String {
    let Some(name) = Path::new(path)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
    else {
        return String::new();
    };
    dirs::home_dir()
        .and_then(|home| {
            home.join(format!("recovered-{id}-{name}"))
                .into_os_string()
                .into_string()
                .ok()
        })
        .filter(|p| valid_destination(p))
        .unwrap_or_default()
}

fn valid_destination(value: &str) -> bool {
    let path = Path::new(value);
    path.is_absolute()
        && path.file_name().is_some()
        && !value.ends_with('/')
        && !value.ends_with("/.")
        && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn export_waits_for_confirmation_and_keeps_the_selected_revision_on_failure() {
        for response in [Some(true), Some(false), None] {
            let (tx, reply) = channel();
            let mut review = Review::Saving {
                id: 7,
                destination: "/tmp/copy".into(),
                reply,
            };
            assert!(!review.finished_export());
            if let Some(success) = response {
                tx.send(success).unwrap();
            }
            drop(tx);
            assert!(review.finished_export());
            if response == Some(true) {
                assert!(
                    matches!(&review, Review::Saved { id: 7, destination } if destination == "/tmp/copy")
                );
            } else {
                assert!(
                    matches!(&review, Review::Edit { id: 7, failed: true, destination } if destination == "/tmp/copy")
                );
            }
            assert!(!review.finished_export());
        }
    }

    #[test]
    fn destination_needs_an_absolute_filename() {
        for path in [
            "",
            "relative",
            "~/copy",
            "/",
            "/tmp/",
            "/tmp/.",
            "/tmp/..",
            "/tmp/a\nb",
        ] {
            assert!(!valid_destination(path));
        }
        assert!(valid_destination("/tmp/edited report"));
    }
}
