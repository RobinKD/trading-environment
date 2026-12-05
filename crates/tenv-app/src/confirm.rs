//! Confirmation of destructive actions (owner decision: anything that deletes, or would
//! overwrite or discard changes, asks first).
//!
//! [`Confirm`] holds at most one [`Confirmation`]: the action waiting for the user's answer and
//! the text shown for it, optionally with a [`Choice`] the dialog prefers over the destructive
//! confirm button (e.g. "Save, then load" next to "Discard and load"). The state machine
//! (request -> pending -> confirmed, preferred choice taken, or cancelled) is plain data,
//! tested without a window; [`Confirm::ui`] draws it as an egui [`Modal`] that
//! blocks the rest of the UI until it is answered.
//!
//! [`Modal`]: egui::Modal

use egui::{Key, Modifiers, RichText};
use tenv_store::{ItemId, WatchlistId};

use crate::panel::PanelId;

/// Seconds after the dialog appears before it accepts a confirmation (button or Enter), so a
/// click or key press meant for what opened it (the second click of a double-click, a quick
/// second Enter) cannot land on the confirm button. Cancelling works at once.
pub const ARM_DELAY: f64 = 0.5;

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
    /// Save the current layout (which has unsaved changes) under its own name `save`, then
    /// load stored layout `load`; nothing is loaded if the save fails.
    SaveThenLoadLayout { save: String, load: String },
}

/// A non-destructive answer offered before the confirm button, and taken by Enter when
/// available and [`Choice::default`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub action: PendingAction,
    /// Button label, e.g. "Save, then load".
    pub label: &'static str,
    /// Why the choice cannot be taken now (the button is shown disabled with this as its
    /// tooltip); `None`: available.
    pub unavailable: Option<String>,
    /// Whether Enter takes this choice (drawn in bold) when it is available; `false` keeps
    /// Enter on the confirm button (e.g. re-loading the open layout, where the user most
    /// likely wants to revert).
    pub default: bool,
}

impl Choice {
    pub fn is_available(&self) -> bool {
        self.unavailable.is_none()
    }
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
    /// A safer answer preferred over the confirm button, if any.
    pub preferred: Option<Choice>,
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
            preferred: None,
        }
    }

    /// Adds a preferred, non-destructive choice (see [`Choice`]).
    pub fn with_preferred(mut self, choice: Choice) -> Self {
        self.preferred = Some(choice);
        self
    }

    /// The preferred choice, if offered and available.
    fn available_preferred(&self) -> Option<&Choice> {
        self.preferred.as_ref().filter(|c| c.is_available())
    }

    /// Whether Enter (and the bold style) goes to the preferred choice.
    fn enter_takes_preferred(&self) -> bool {
        self.available_preferred().is_some_and(|c| c.default)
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
    /// Input time when the dialog was first drawn; the confirm answer is accepted from
    /// [`ARM_DELAY`] later.
    opened_at: Option<f64>,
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
        self.opened_at = None;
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
        self.opened_at = None;
        self.pending.take().map(|c| c.action)
    }

    /// The user took the [preferred choice](Confirmation::preferred): returns its action.
    /// `None` (and the question stays open) if no choice is offered or it is unavailable.
    pub fn choose_preferred(&mut self) -> Option<PendingAction> {
        let action = self.pending.as_ref()?.available_preferred()?.action.clone();
        self.fresh = false;
        self.opened_at = None;
        self.pending = None;
        Some(action)
    }

    /// The user cancelled: the action is dropped.
    pub fn cancel(&mut self) {
        self.fresh = false;
        self.opened_at = None;
        self.pending = None;
    }

    /// Draws the pending confirmation as a modal dialog: the preferred choice (if offered), the
    /// confirm button and "Cancel". Enter (a new press, not key repeat) takes the default
    /// answer, drawn in bold: the preferred choice when available and marked default, else the
    /// confirm button
    /// (Enter on a focused "Cancel" cancels). Escape, "Cancel" or a click outside the dialog
    /// cancels. The preferred choice and the confirm answer are only accepted [`ARM_DELAY`]
    /// after the dialog appeared. Returns the answer given in this frame, if any.
    pub fn ui(&mut self, ctx: &egui::Context) -> Option<Answer> {
        let c = self.pending.as_ref()?;
        // Input of the frame that opened the dialog belongs to whatever opened it.
        let live = !std::mem::take(&mut self.fresh);
        let now = ctx.input(|i| i.time);
        let since_open = now - *self.opened_at.get_or_insert(now);
        let armed = live && since_open >= ARM_DELAY;
        if !armed {
            let wait = (ARM_DELAY - since_open).max(0.0);
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
        }
        let default_preferred = c.enter_takes_preferred();
        let mut answer = None;
        let modal = egui::Modal::new(egui::Id::unique("tenv-confirm")).show(ctx, |ui| {
            ui.set_max_width(380.0);
            ui.heading(c.title.as_str());
            ui.add_space(6.0);
            ui.label(c.message.as_str());
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if let Some(p) = &c.preferred {
                    let text = RichText::new(p.label);
                    let button = egui::Button::new(if default_preferred {
                        text.strong()
                    } else {
                        text
                    });
                    let mut resp = ui.add_enabled(armed && p.is_available(), button);
                    if let Some(why) = &p.unavailable {
                        resp = resp.on_disabled_hover_text(why.as_str());
                    }
                    if resp.clicked() {
                        answer = Some(Picked::Preferred);
                    }
                }
                let text = RichText::new(c.confirm_label);
                let confirm = egui::Button::new(if default_preferred {
                    text
                } else {
                    text.strong()
                });
                if ui.add_enabled(armed, confirm).clicked() {
                    answer = Some(Picked::Confirm);
                }
                if ui.button("Cancel").clicked() {
                    answer = Some(Picked::Cancel);
                }
            });
            ui.min_rect()
        });
        self.dialog_rect = Some(modal.inner);
        if live && answer.is_none() {
            if consume_enter_press(ctx) && armed {
                answer = Some(if default_preferred {
                    Picked::Preferred
                } else {
                    Picked::Confirm
                });
            } else if modal.should_close() {
                answer = Some(Picked::Cancel);
            }
        }
        match answer? {
            Picked::Preferred => self.choose_preferred().map(Answer::Confirmed),
            Picked::Confirm => self.confirm().map(Answer::Confirmed),
            Picked::Cancel => {
                self.cancel();
                Some(Answer::Cancelled)
            }
        }
    }
}

/// The button (or key) answered in one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Picked {
    Preferred,
    Confirm,
    Cancel,
}

/// Consumes this frame's Enter presses; `true` if one of them is a new press. Key-repeat events
/// of a held Enter (e.g. the one that submitted the "Save as" field and opened the dialog) do
/// not count, so holding Enter cannot confirm a dialog.
fn consume_enter_press(ctx: &egui::Context) -> bool {
    ctx.input_mut(|i| {
        let mut new_press = false;
        i.events.retain(|e| match e {
            egui::Event::Key {
                key: Key::Enter,
                pressed: true,
                repeat,
                modifiers,
                ..
            } if modifiers.matches_logically(Modifiers::NONE) => {
                new_press |= !repeat;
                false
            }
            _ => true,
        });
        new_press
    })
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

    fn key_event(key: Key, pressed: bool) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    /// A key pressed and released.
    fn key(key: Key) -> Vec<Event> {
        vec![key_event(key, true), key_event(key, false)]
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

    /// One empty frame, [`ARM_DELAY`] after the previous one.
    fn wait(ctx: &egui::Context, c: &mut Confirm) {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0))),
            time: Some(ctx.input(|i| i.time) + ARM_DELAY),
            ..Default::default()
        };
        ctx.run_ui(input, |ui| assert_eq!(c.ui(ui.ctx()), None))
            .drop_without_applying_deltas();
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
        wait(&ctx, &mut c);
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
        wait(&ctx, &mut c);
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

    #[test]
    fn held_enter_does_not_confirm() {
        let ctx = egui::Context::default();
        let mut c = Confirm::default();
        c.request(delete_layout("Swing"));
        // Enter goes down in the "Save as" field (opening the dialog) and is held: the OS sends
        // key-repeat presses, which are not a new decision.
        assert_eq!(frame(&ctx, &mut c, vec![key_event(Key::Enter, true)]), None);
        for _ in 0..3 {
            let repeat = vec![key_event(Key::Enter, true)];
            assert_eq!(frame(&ctx, &mut c, repeat), None, "held Enter");
        }
        assert_eq!(
            frame(&ctx, &mut c, vec![key_event(Key::Enter, false)]),
            None
        );
        assert!(c.is_pending());
        // A new press confirms.
        wait(&ctx, &mut c);
        assert_eq!(frame(&ctx, &mut c, key(Key::Enter)), deleted("Swing"));
    }

    #[test]
    fn early_clicks_and_enter_do_not_confirm() {
        let ctx = egui::Context::default();
        let mut c = Confirm::default();
        c.request(delete_layout("Swing"));
        frame(&ctx, &mut c, vec![]);
        frame(&ctx, &mut c, vec![]);
        let dialog = c.dialog_rect.unwrap();
        c.cancel();
        frame(&ctx, &mut c, vec![]);
        let mut hits = 0;
        for y in (dialog.top() as i32 + 2..dialog.bottom() as i32 - 2).step_by(3) {
            for x in (dialog.left() as i32 + 2..dialog.right() as i32 - 2).step_by(5) {
                c.request(delete_layout("Swing"));
                frame(&ctx, &mut c, vec![]); // opening frame
                if frame(&ctx, &mut c, click(pos2(x as f32, y as f32))) == deleted("Swing") {
                    hits += 1;
                }
                // A quick second Enter (e.g. a double press in the "Save as" field).
                if frame(&ctx, &mut c, key(Key::Enter)) == deleted("Swing") {
                    hits += 1;
                }
                c.cancel();
                frame(&ctx, &mut c, vec![]);
            }
        }
        assert_eq!(hits, 0, "a click or Enter right after opening confirmed");

        // Once armed, both work.
        c.request(delete_layout("Swing"));
        frame(&ctx, &mut c, vec![]);
        wait(&ctx, &mut c);
        assert_eq!(frame(&ctx, &mut c, key(Key::Enter)), deleted("Swing"));
    }

    fn load_over_changes(available: bool) -> Confirmation {
        Confirmation::new(
            PendingAction::LoadLayout {
                name: "Swing".into(),
            },
            "Unsaved layout changes",
            "The layout Default has unsaved changes.",
            "Discard and load",
        )
        .with_preferred(Choice {
            action: PendingAction::SaveThenLoadLayout {
                save: "Default".into(),
                load: "Swing".into(),
            },
            label: "Save, then load",
            unavailable: (!available).then(|| "no name".to_owned()),
            default: true,
        })
    }

    fn discarded() -> Option<Answer> {
        Some(Answer::Confirmed(PendingAction::LoadLayout {
            name: "Swing".into(),
        }))
    }

    fn saved_then_loaded() -> Option<Answer> {
        Some(Answer::Confirmed(PendingAction::SaveThenLoadLayout {
            save: "Default".into(),
            load: "Swing".into(),
        }))
    }

    #[test]
    fn preferred_choice_state() {
        let mut c = Confirm::default();
        assert_eq!(c.choose_preferred(), None, "nothing pending");
        // No choice offered: the question stays open.
        c.request(delete_layout("Swing"));
        assert_eq!(c.choose_preferred(), None);
        assert!(c.is_pending());
        c.cancel();

        c.request(load_over_changes(true));
        assert_eq!(
            c.choose_preferred(),
            Some(PendingAction::SaveThenLoadLayout {
                save: "Default".into(),
                load: "Swing".into()
            })
        );
        assert!(!c.is_pending());

        // An unavailable choice cannot be taken; the destructive answer still can.
        c.request(load_over_changes(false));
        assert_eq!(c.choose_preferred(), None);
        assert!(c.is_pending());
        assert_eq!(
            c.confirm(),
            Some(PendingAction::LoadLayout {
                name: "Swing".into()
            })
        );
    }

    #[test]
    fn enter_takes_the_preferred_choice_when_available() {
        let ctx = egui::Context::default();
        let mut c = Confirm::default();
        c.request(load_over_changes(true));
        assert_eq!(frame(&ctx, &mut c, key(Key::Enter)), None, "opening frame");
        assert_eq!(frame(&ctx, &mut c, key(Key::Enter)), None, "not armed");
        // Enter held down from before the dialog was armed does not count either.
        let down = vec![key_event(Key::Enter, true)];
        assert_eq!(frame(&ctx, &mut c, down), None);
        wait(&ctx, &mut c);
        let repeat = vec![key_event(Key::Enter, true)];
        assert_eq!(frame(&ctx, &mut c, repeat), None, "held Enter");
        let up = vec![key_event(Key::Enter, false)];
        assert_eq!(frame(&ctx, &mut c, up), None);
        assert_eq!(frame(&ctx, &mut c, key(Key::Enter)), saved_then_loaded());

        c.request(load_over_changes(false));
        frame(&ctx, &mut c, vec![]);
        wait(&ctx, &mut c);
        assert_eq!(frame(&ctx, &mut c, key(Key::Enter)), discarded());

        c.request(load_over_changes(true));
        frame(&ctx, &mut c, vec![]);
        assert_eq!(
            frame(&ctx, &mut c, key(Key::Escape)),
            Some(Answer::Cancelled)
        );
    }

    #[test]
    fn enter_stays_on_confirm_when_the_preferred_choice_is_not_default() {
        let ctx = egui::Context::default();
        let mut c = Confirm::default();
        let mut reload = load_over_changes(true);
        if let Some(p) = reload.preferred.as_mut() {
            p.default = false;
        }
        c.request(reload.clone());
        frame(&ctx, &mut c, vec![]);
        wait(&ctx, &mut c);
        assert_eq!(frame(&ctx, &mut c, key(Key::Enter)), discarded());
        // The choice itself can still be taken (by its button).
        c.request(reload);
        assert_eq!(
            c.choose_preferred(),
            Some(PendingAction::SaveThenLoadLayout {
                save: "Default".into(),
                load: "Swing".into(),
            })
        );
    }

    /// Clicks along the dialog's button row, left to right, and returns the answers in the
    /// order the buttons were hit (each hit answers, so the dialog is reopened).
    fn buttons(ctx: &egui::Context, c: &mut Confirm, make: fn() -> Confirmation) -> Vec<Answer> {
        c.request(make());
        frame(ctx, c, vec![]);
        frame(ctx, c, vec![]);
        wait(ctx, c);
        let dialog = c.dialog_rect.expect("dialog shown");
        let y = dialog.bottom() - 8.0;
        let mut hits = Vec::new();
        for x in (dialog.left() as i32 + 2..dialog.right() as i32 - 2).step_by(4) {
            if let Some(a) = frame(ctx, c, click(pos2(x as f32, y))) {
                if hits.last() != Some(&a) {
                    hits.push(a);
                }
                c.request(make());
                frame(ctx, c, vec![]);
                wait(ctx, c);
            }
        }
        c.cancel();
        hits
    }

    #[test]
    fn three_buttons_in_order() {
        let ctx = egui::Context::default();
        let mut c = Confirm::default();
        let all = [
            saved_then_loaded().unwrap(),
            discarded().unwrap(),
            Answer::Cancelled,
        ];
        assert_eq!(buttons(&ctx, &mut c, || load_over_changes(true)), all);
        // The unavailable choice is shown but cannot be clicked.
        assert_eq!(buttons(&ctx, &mut c, || load_over_changes(false)), all[1..]);
    }
}
