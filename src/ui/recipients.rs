use std::ops::Range;

use egui::{
    Context, Id, Key, Modifiers, Popup, TextEdit, Ui,
    text::{CCursor, CCursorRange},
};
use lettre::message::Mailbox;

use crate::{mime::parse_mailboxes, model::Account, store::Store};

#[derive(Default)]
pub(super) struct RecipientEditor {
    account: String,
    contacts: Vec<Mailbox>,
    active: Option<Suggestions>,
}

struct Suggestions {
    field: Id,
    query: String,
    selected: usize,
    count: usize,
    dismissed: bool,
}

impl RecipientEditor {
    pub(super) fn refresh_contacts(&mut self) {
        self.account.clear();
    }

    pub(super) fn dismiss(&mut self, ctx: &Context) -> bool {
        if let Some(active) = &mut self.active
            && !active.dismissed
            && active.count > 0
            && ctx.memory(|mem| mem.has_focus(active.field))
        {
            active.dismissed = true;
            return true;
        }
        false
    }

    pub(super) fn field(
        &mut self,
        ui: &mut Ui,
        label: &str,
        value: &mut String,
        account: Option<&Account>,
        store: &Store,
        focus: bool,
    ) -> bool {
        let id = ui.make_persistent_id(("recipient", label));
        let popup_id = id.with("suggestions");
        let focused = ui.memory(|mem| mem.has_focus(id));
        let enter = focused && ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
        let mut choose = false;
        if let Some(active) = &mut self.active
            && focused
            && active.field == id
            && active.count > 0
            && !active.dismissed
        {
            ui.input_mut(|input| {
                if input.consume_key(Modifiers::NONE, Key::ArrowDown) {
                    active.selected = (active.selected + 1) % active.count;
                }
                if input.consume_key(Modifiers::NONE, Key::ArrowUp) {
                    active.selected = (active.selected + active.count - 1) % active.count;
                }
                choose = input.consume_key(Modifiers::NONE, Key::Tab);
            });
        }
        let hint = if label == "To" {
            "name@example.com"
        } else {
            ""
        };
        let mut edit = TextEdit::singleline(value)
            .return_key(None)
            .frame(false)
            .hint_text(hint)
            .id(id)
            .desired_width(f32::INFINITY)
            .show(ui);
        if focus {
            edit.response.request_focus();
        }
        let changed = edit.response.changed();
        let pointer_in_menu = self
            .active
            .as_ref()
            .is_some_and(|active| active.field == id)
            && ui.ctx().read_response(popup_id).is_some_and(|popup| {
                ui.ctx()
                    .pointer_hover_pos()
                    .is_some_and(|point| popup.rect.contains(point))
            });
        if !(edit.response.has_focus() || choose || pointer_in_menu) {
            if self
                .active
                .as_ref()
                .is_some_and(|active| active.field == id)
            {
                self.active = None;
            }
            return changed;
        }
        let Some(account) = account else {
            self.active = None;
            if enter {
                edit.response.surrender_focus();
            }
            return changed;
        };
        let cursor = edit
            .cursor_range
            .or_else(|| edit.state.cursor.char_range())
            .map_or(value.chars().count(), |range| range.primary.index);
        let token = recipient_at(value, cursor);
        let query = value[token.clone()].trim();
        let query = query
            .rsplit_once('<')
            .map_or(query, |(_, tail)| tail)
            .trim_start_matches('"')
            .trim()
            .to_lowercase();
        if query.is_empty() || query.ends_with('>') {
            self.active = None;
            if enter {
                edit.response.surrender_focus();
            }
            return changed;
        }
        if account.id != self.account {
            self.contacts = store.recipient_contacts(account).unwrap_or_default();
            self.account.clone_from(&account.id);
            self.active = None;
        }

        let existing = [&value[..token.start], &value[token.end..]]
            .into_iter()
            .flat_map(|part| parse_mailboxes(part.trim().trim_matches(',').trim()))
            .collect::<Vec<_>>();
        let mut matches = self
            .contacts
            .iter()
            .filter_map(|contact| {
                let email: &str = contact.email.as_ref();
                if existing
                    .iter()
                    .any(|other| email.eq_ignore_ascii_case(other.email.as_ref()))
                {
                    return None;
                }
                let address = email.to_ascii_lowercase();
                let name = contact.name.as_deref().unwrap_or("").to_lowercase();
                if address == query && value[token.clone()].trim() == email {
                    return None;
                }
                let rank = if address.starts_with(&query) || name.starts_with(&query) {
                    0
                } else if name.split_whitespace().any(|word| word.starts_with(&query)) {
                    1
                } else if address.contains(&query) || name.contains(&query) {
                    2
                } else {
                    return None;
                };
                Some((rank, contact))
            })
            .collect::<Vec<_>>();
        matches.sort_by_key(|(rank, _)| *rank);
        matches.truncate(7);
        if matches.is_empty() {
            self.active = None;
            if enter {
                edit.response.surrender_focus();
            }
            return changed;
        }
        if !self
            .active
            .as_ref()
            .is_some_and(|active| active.field == id && active.query == query)
        {
            self.active = Some(Suggestions {
                field: id,
                query,
                selected: 0,
                count: matches.len(),
                dismissed: false,
            });
        }
        let active = self
            .active
            .as_mut()
            .expect("recipient suggestions initialized");
        active.count = matches.len();
        active.selected = active.selected.min(matches.len() - 1);
        if active.dismissed {
            if enter {
                edit.response.surrender_focus();
            }
            return changed;
        }

        let clicked = Popup::from_response(&edit.response)
            .id(popup_id)
            .open(true)
            .gap(3.)
            .width(edit.response.rect.width().clamp(240., 420.))
            .show(|ui| {
                matches
                    .iter()
                    .enumerate()
                    .find_map(|(index, (_, contact))| {
                        let email: &str = contact.email.as_ref();
                        let label = match &contact.name {
                            Some(name) => format!("{name}  <{email}>"),
                            None => email.to_owned(),
                        };
                        ui.selectable_label(index == active.selected, label)
                            .clicked()
                            .then_some(index)
                    })
            })
            .and_then(|response| response.inner);
        if let Some(index) = clicked.or_else(|| (enter || choose).then_some(active.selected)) {
            let address = matches[index].1.to_string();
            let cursor = replace_recipient(value, token, &address);
            edit.state
                .cursor
                .set_char_range(Some(CCursorRange::one(CCursor::new(cursor))));
            edit.state.store(ui.ctx(), id);
            edit.response.request_focus();
            self.active = None;
            true
        } else {
            changed
        }
    }
}

fn recipient_at(value: &str, cursor: usize) -> Range<usize> {
    let at = value
        .char_indices()
        .nth(cursor)
        .map_or(value.len(), |(at, _)| at);
    let (mut start, mut quoted, mut escaped, mut bracketed) = (0, false, false, false);
    for (index, ch) in value.char_indices() {
        if std::mem::take(&mut escaped) {
            continue;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '<' if !quoted => bracketed = true,
            '>' if !quoted => bracketed = false,
            ',' if !quoted && !bracketed => {
                if index >= at {
                    return start..index;
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    start..value.len()
}

fn replace_recipient(value: &mut String, token: Range<usize>, address: &str) -> usize {
    let leading_space = if token.start == 0 { "" } else { " " };
    let separator = if token.end == value.len() { ", " } else { "" };
    let inserted = format!("{leading_space}{address}{separator}");
    let cursor = value[..token.start].chars().count() + inserted.chars().count();
    value.replace_range(token, &inserted);
    cursor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_completes_the_top_match_from_the_current_accounts_disk_cache() -> anyhow::Result<()> {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        use egui::{CentralPanel, Event, RawInput};

        use crate::model::RemoteMessage;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mail.sqlite");
        let account = |id: &str| Account {
            id: id.into(),
            name: id.into(),
            email: format!("{id}@example.org"),
            credentials: Default::default(),
        };
        let [cmu, home] = [account("cmu"), account("home")];
        let mut store = Store::open(&path)?;
        store.apply_messages(
            &cmu.id,
            1,
            vec![
                RemoteMessage {
                    id: "sent".into(),
                    thread_id: "sent".into(),
                    label_ids: vec!["SENT".into()],
                    internal_date: "1".into(),
                    raw: Some(URL_SAFE_NO_PAD.encode(
                        "From: cmu@example.org\r\nTo: Ariel River <ariver@andrew.cmu.edu>\r\n\r\nHi",
                    )),
                },
                RemoteMessage {
                    id: "received".into(),
                    thread_id: "received".into(),
                    label_ids: vec!["INBOX".into()],
                    internal_date: "2".into(),
                    raw: Some(URL_SAFE_NO_PAD.encode(
                        "From: Ari Lee <ari@example.org>\r\nTo: cmu@example.org\r\n\r\nHi",
                    )),
                },
            ],
            &[],
        )?;
        assert_eq!(store.recipient_contacts(&cmu)?.len(), 2);
        drop(store);
        let cached: bool = rusqlite::Connection::open(&path)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM recipient_contacts WHERE account='cmu' AND addresses LIKE '%ariver@andrew.cmu.edu%')",
            [],
            |row| row.get(0),
        )?;
        assert!(cached);
        let store = Store::open(&path)?;
        let ctx = Context::default();
        let mut editor = RecipientEditor::default();
        let mut value = String::new();
        let mut frame = |account, events, focus| {
            let _ = ctx.run(
                RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    CentralPanel::default().show(ctx, |ui| {
                        editor.field(ui, "To", &mut value, Some(account), &store, focus);
                    });
                },
            );
            (
                value.clone(),
                editor.active.as_ref().map(|active| active.count),
            )
        };
        frame(&home, vec![], true);
        assert_eq!(
            frame(&home, vec![Event::Text("ar".into())], false),
            ("ar".into(), None)
        );
        assert_eq!(frame(&cmu, vec![], false), ("ar".into(), Some(2)));
        let enter = Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        assert_eq!(
            frame(&cmu, vec![Event::Text("i".into()), enter.clone()], false),
            ("Ariel River <ariver@andrew.cmu.edu>, ".into(), None)
        );
        let (to, suggestions) = frame(&cmu, vec![Event::Text("ari".into()), enter], false);
        assert_eq!(
            to,
            "Ariel River <ariver@andrew.cmu.edu>, Ari Lee <ari@example.org>, "
        );
        assert!(suggestions.is_none());
        let draft = crate::model::Draft {
            to,
            ..Default::default()
        };
        let encoded = crate::mime::encode(&draft, &cmu, |_| unreachable!())?;
        let message = crate::mime::inspect(&crate::mime::decode(&encoded)?);
        let addresses: Vec<_> = parse_mailboxes(&message.recipients)
            .into_iter()
            .map(|mailbox| mailbox.email.to_string())
            .collect();
        assert_eq!(addresses, ["ariver@andrew.cmu.edu", "ari@example.org"]);
        Ok(())
    }

    #[test]
    fn completes_the_recipient_under_the_unicode_cursor_and_keeps_quoted_commas() {
        let mut value = String::from("\"García, Bea\" <bea@example.org>, Jac, later@example.org");
        let cursor = value[..value.find("Jac").unwrap() + 2].chars().count();
        let token = recipient_at(&value, cursor);
        assert_eq!(&value[token.clone()], " Jac");
        replace_recipient(&mut value, token, "Jack <jack@example.org>");
        assert_eq!(
            value,
            "\"García, Bea\" <bea@example.org>, Jack <jack@example.org>, later@example.org"
        );
    }
}
