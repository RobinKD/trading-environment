//! Confirmation of destructive actions (owner decision: anything that deletes, or would
//! overwrite or discard changes, asks first).
//!
//! [`Confirm`] holds at most one [`Confirmation`]: the action waiting for the user's answer and
//! the text shown for it. The state machine (request -> pending -> confirmed or cancelled) is
//! plain data, tested without a window; [`Confirm::ui`] draws it as an egui [`Modal`] that
//! blocks the rest of the UI until it is answered.
//!
//! [`Modal`]: egui::Modal

use egui::{Key, Modifiers, RichText};
use tenv_store::{ItemId, WatchlistId};

use crate::panel::PanelId;

/// An action carried out only after the user confirms it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingAction {
    /// Remove a symbol row or a section from the list shown in watchlist panel `panel`.
    RemoveWatchlistItem { panel: PanelId, item: ItemId },
    /// Delete stored watchlist `list` (shown in watchlist panel `panel` when requested).
    DeleteWatchlist { panel: PanelId, list: WatchlistId },
    /// Delete stored layout `name`.
    DeleteLayout { name: String },
    /// Replace the current layout (which has unsaved changes) with stored layout `name`.
    LoadLayout { name: String },
    /// Save the current layout as `name`, replacing the stored layout of that name.
    SaveLayoutAs { name: String },
}

/// A pending confirmation: the action and the text of the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation {
    pub action: PendingAction,
    /// Dialog heading, e.g. "Remove symbol".
    pub title: String,
    /// The question, naming the object, e.g. "Remove AAPL from Default?".
    pub message: String,
    /// Label of the confirm button, e.g. "Remove".
    pub confirm_label: &'static str,
}

impl Confirmation {
    pub fn new(
        action: PendingAction,
        title: impl Into<String>,
        message: impl Into<String>,
        confirm_label: &'static str,
    ) -> Self {
        Self {
            action,
            title: title.into(),
            message: message.into(),
            confirm_label,
        }
    }
}

/// The user's answer to the dialog in one frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Confirmed(PendingAction),
    Cancelled,
}

/// The confirmation state: nothing, or one action waiting for an answer.
#[derive(Debug, Default)]
pub struct Confirm {
    pending: Option<Confirmation>,
    /// The dialog has not been drawn yet. Keys are ignored in its first frame, so the Enter
    /// that submitted a text field (e.g. "Save as") cannot also confirm the dialog it opened.
    fresh: bool,
    /// Where the dialog's content was drawn last (for tests).
    dialog_rect: Option<egui::Rect>,
}

impl Confirm {
    /// Asks for confirmation of `c`. Returns `false` (and drops `c`) while another
    /// confirmation is pending: the earlier question is answered first, and nothing is
    /// carried out without its own answer.
    pub fn request(&mut self, c: Confirmation) -> bool {
        if self.pending.is_some() {
            tracing::debug!("confirmation already pending; dropped {:?}", c.action);
            return false;
        }
        self.pending = Some(c);
        self.fresh = true;
        true
    }

    /// The confirmation waiting for an answer.
    pub fn pending(&self) -> Option<&Confirmation> {
        self.pending.as_ref()
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// The user confirmed: returns the action to carry out (`None` if nothing was pending).
    pub fn confirm(&mut self) -> Option<PendingAction> {
        self.fresh = false;
        self.pending.take().map(|c| c.action)
    }

    /// The user cancelled: the action is dropped.
    pub fn cancel(&mut self) {
        self.fresh = false;
        self.pending = None;
    }

    /// Draws the pending confirmation as a modal dialog. Enter or the confirm button confirms
    /// (Enter on a focused "Cancel" cancels); Escape, "Cancel" or a click outside the dialog
    /// cancels. Returns the answer given in this frame, if any.
    pub fn ui(&mut self, ctx: &egui::Context) -> Option<Answer> {
        let c = self.pending.as_ref()?;
        // Input of the frame that opened the dialog belongs to whatever opened it.
        let live = !std::mem::take(&mut self.fresh);
        let mut answer = None;
        let modal = egui::Modal::new(egui::Id::unique("tenv-confirm")).show(ctx, |ui| {
            ui.set_max_width(380.0);
            ui.heading(c.title.as_str());
            ui.add_space(6.0);
            ui.label(c.message.as_str());
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button(RichText::new(c.confirm_label).strong()).clicked() {
                    answer = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    answer = Some(false);
                }
            });
            ui.min_rect()
        });
        self.dialog_rect = Some(modal.inner);
        if live && answer.is_none() {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                answer = Some(true);
            } else if modal.should_close() {
                answer = Some(false);
            }
        }
        match answer? {
            true => self.confirm().map(Answer::Confirmed),
            false => {
                self.cancel();
                Some(Answer::Cancelled)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, Event, PointerButton, RawInput, Rect};

    fn delete_layout(name: &str) -> Confirmation {
        Confirmation::new(
            PendingAction::DeleteLayout { name: name.into() },
            "Delete layout",
            format!("Delete the saved layout {name}?"),
            "Delete",
        )
    }

    fn deleted(name: &str) -> Option<Answer> {
        Some(Answer::Confirmed(PendingAction::DeleteLayout {
            name: name.into(),
        }))
    }

    fn key(key: Key) -> Vec<Event> {
        vec![Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]
    }

    fn click(at: egui::Pos2) -> Vec<Event> {
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        vec![Event::PointerMoved(at), button(true), button(false)]
    }

    /// One frame of the dialog with `events`; returns the answer.
    fn frame(ctx: &egui::Context, c: &mut Confirm, events: Vec<Event>) -> Option<Answer> {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0))),
            events,
            ..Default::default()
        };
        let mut answer = None;
        ctx.run_ui(input, |ui| answer = c.ui(ui.ctx()))
            .drop_without_applying_deltas();
        answer
    }

    #[test]
    fn request_confirm_and_cancel() {
        let mut c = Confirm::default();
        assert!(!c.is_pending());
        assert_eq!(c.confirm(), None, "nothing to confirm");
        assert!(c.request(delete_layout("Swing")));
        assert_eq!(
            c.pending().map(|p| p.message.as_str()),
            Some("Delete the saved layout Swing?")
        );
        // A second request does not replace the open question.
        assert!(!c.request(delete_layout("Other")));
        assert_eq!(
            c.confirm(),
            Some(PendingAction::DeleteLayout {
                name: "Swing".into()
            })
        );
        assert!(!c.is_pending());

        assert!(c.request(delete_layout("Swing")));
        c.cancel();
        assert!(!c.is_pending());
        assert_eq!(c.confirm(), None, "a cancelled action is gone");
    }

    #[test]
    fn dialog_keys() {
        let ctx = egui::Context::default();
        let mut c = Confirm::default();
        assert_eq!(
            frame(&ctx, &mut c, key(Key::Enter)),
            None,
            "nothing pending"
        );

        // The Enter that opened the dialog (e.g. in the "Save as" field) does not confirm it.
        c.request(delete_layout("Swing"));
        assert_eq!(frame(&ctx, &mut c, key(Key::Enter)), None);
        assert!(c.is_pending());
        assert_eq!(frame(&ctx, &mut c, vec![]), None);
        assert_eq!(frame(&ctx, &mut c, key(Key::Enter)), deleted("Swing"));
        assert!(!c.is_pending());

        c.request(delete_layout("Swing"));
        assert_eq!(frame(&ctx, &mut c, key(Key::Escape)), None, "first frame");
        assert_eq!(
            frame(&ctx, &mut c, key(Key::Escape)),
            Some(Answer::Cancelled)
        );
        assert!(!c.is_pending());
        assert_eq!(frame(&ctx, &mut c, key(Key::Enter)), None);
    }

    #[test]
    fn dialog_buttons_and_backdrop() {
        let ctx = egui::Context::default();
        let mut c = Confirm::default();
        c.request(delete_layout("Swing"));
        // egui measures a new area in its first frame and centres it from the second.
        frame(&ctx, &mut c, vec![]);
        frame(&ctx, &mut c, vec![]);
        let dialog = c.dialog_rect.expect("dialog shown");
        assert!(
            dialog.center().distance(pos2(400.0, 300.0)) < 20.0,
            "centred: {dialog:?}"
        );
        // Scan the dialog left to right, top to bottom: text does nothing, the first button
        // hit is the confirm button.
        let mut answer = None;
        'scan: for y in (dialog.top() as i32 + 2..dialog.bottom() as i32 - 2).step_by(3) {
            for x in (dialog.left() as i32 + 2..dialog.right() as i32 - 2).step_by(5) {
                answer = frame(&ctx, &mut c, click(pos2(x as f32, y as f32)));
                if answer.is_some() {
                    break 'scan;
                }
            }
        }
        assert_eq!(answer, deleted("Swing"));

        // A click outside the dialog cancels.
        c.request(delete_layout("Swing"));
        frame(&ctx, &mut c, vec![]);
        assert_eq!(
            frame(&ctx, &mut c, click(pos2(10.0, 10.0))),
            Some(Answer::Cancelled)
        );
        assert!(!c.is_pending());
    }
}
