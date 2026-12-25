use egui::{self, Context, Frame, Margin, Ui};
use reqwest::Url;

use super::MailApp;
use crate::{
    auth::SignIn,
    model::Account,
    sync::{Command, Event},
};

pub(super) struct Pending {
    url: Url,
    task: tokio::task::AbortHandle,
}

impl MailApp {
    fn needs_sign_in(&self, id: &str) -> bool {
        self.statuses
            .get(id)
            .is_some_and(|status| status.signed_out)
    }

    pub(super) fn sign_in(&mut self, ctx: &Context, account: &Account) {
        if let Some(pending) = self.sign_ins.get(&account.id) {
            let url = pending.url.clone();
            self.open_mail_link(&url);
            return;
        }
        let sign_in = match SignIn::begin(account.clone()) {
            Ok(sign_in) => sign_in,
            Err(error) => return self.toast(format!("{} · {error:#}", account.name), true),
        };
        let url = sign_in.url.clone();
        let (id, events, ctx) = (account.id.clone(), self.event_tx.clone(), ctx.clone());
        let task = self.runtime.spawn(async move {
            let result = sign_in.finish().await.map_err(|error| format!("{error:#}"));
            let _ = events.send(Event::SignIn(id, result));
            ctx.request_repaint();
        });
        self.sign_ins.insert(
            account.id.clone(),
            Pending {
                url: url.clone(),
                task: task.abort_handle(),
            },
        );
        self.open_mail_link(&url);
    }

    /// Start with the first signed-out account, or show every account in Settings.
    pub(super) fn sign_in_shortcut(&mut self, ctx: &Context) {
        let account = self
            .accounts
            .iter()
            .find(|account| self.needs_sign_in(&account.id))
            .cloned();
        match account {
            Some(account) => self.sign_in(ctx, &account),
            None => self.set_modal(super::Modal::Settings),
        }
    }

    pub(super) fn signed_in(&mut self, id: &str, result: Result<(), String>) {
        let was_pending = self.sign_ins.remove(id).is_some();
        let name = self
            .account(id)
            .map(|account| account.name.clone())
            .unwrap_or_default();
        match result {
            Ok(()) => {
                if let Some(status) = self.statuses.get_mut(id) {
                    status.message = "Refreshing Gmail".into();
                    status.failed = false;
                    status.signed_out = false;
                }
                // Pick up everything that waited for the sign-in.
                self.command(id, Command::MailboxQueued);
                self.command(id, Command::SendQueued);
                self.command(id, Command::Refresh);
                self.toast(format!("{name} · Signed in"), false);
            }
            Err(error) if was_pending => self.toast(format!("{name} · {error}"), true),
            Err(_) => {}
        }
    }

    pub(super) fn sign_in_controls(&mut self, ui: &mut Ui, account: &Account) {
        if self.sign_ins.contains_key(&account.id) {
            if ui.button("Open page again").clicked() {
                self.sign_in(ui.ctx(), account);
            }
            if ui.button("Cancel").clicked()
                && let Some(pending) = self.sign_ins.remove(&account.id)
            {
                pending.task.abort();
            }
        } else if self.needs_sign_in(&account.id) {
            if self.theme.primary(ui, "Sign in").clicked() {
                self.sign_in(ui.ctx(), account);
            }
        } else if ui.button("Sign in again").clicked() {
            self.sign_in(ui.ctx(), account);
        }
    }

    pub(super) fn sign_in_banner(&mut self, ctx: &Context) {
        let t = self.theme;
        let accounts: Vec<_> = self
            .accounts
            .iter()
            .filter(|account| {
                self.needs_sign_in(&account.id) || self.sign_ins.contains_key(&account.id)
            })
            .cloned()
            .collect();
        for account in accounts {
            egui::TopBottomPanel::bottom(egui::Id::new(("sign-in", &account.id)))
                .frame(
                    Frame::new()
                        .fill(t.surface)
                        .inner_margin(Margin::symmetric(16, 8)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if self.sign_ins.contains_key(&account.id) {
                            ui.label(format!(
                                "Finish signing in to {} in your browser",
                                account.email
                            ));
                        } else {
                            ui.colored_label(
                                t.error,
                                format!("Google signed you out of {}", account.email),
                            );
                        }
                        self.sign_in_controls(ui, &account);
                    });
                });
        }
    }
}
