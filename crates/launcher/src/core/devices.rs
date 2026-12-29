//! Presence, pairing in both directions and the single outgoing session.

use std::time::SystemTime;

use anyhow::{Result, ensure};
use deskstream_client::Report;
use deskstream_client::settings::OnOpen;
use deskstream_net::identity::Fingerprint;
use deskstream_net::store::KnownHost;
use deskstream_net::{NetError, Pin};

use super::{Connections, HostControl, Launcher, Session, System, Updater, Watched, own_settings};
use crate::rows::{self, Action, HostEntry, Observation};
use crate::state::Format;
use crate::ui::Page;

impl<H: HostControl, C: Connections, O: System, U: Updater> Launcher<H, C, O, U> {
    pub fn entries(&self) -> impl Iterator<Item = &HostEntry> {
        self.hosts.iter().map(|watch| &watch.entry)
    }

    pub(super) fn watch(&mut self, host: KnownHost) {
        let last_used = self.remembered.last_used(&host.address);
        let notes = self.remembered.notes(&host.address);
        let mut entry = HostEntry::new(host, last_used, notes);
        own_settings(&mut entry, &self.settings);
        let id = self.next_id;
        self.next_id += 1;
        // A re-pair can replace a watch while its child still owns the screen.
        if let Some(session) = &mut self.session
            && session.peer.fingerprint == entry.known.fingerprint
            && !self.hosts.iter().any(|watch| watch.id == session.id)
        {
            session.id = id;
            entry.session_here = true;
        }
        let guard = self.connections.watch(id, entry.known.clone());
        self.hosts.push(Watched { id, entry, guard });
        self.updates.cards = true;
    }

    pub fn observe(&mut self, id: u64, observation: Observation) {
        // A watch stopped by forgetting its device may still have news on the way.
        let Some(index) = self.hosts.iter().position(|watch| watch.id == id) else {
            return;
        };
        let entry = &mut self.hosts[index].entry;
        if matches!(observation, Observation::RoundTrip(_)) {
            if self.visible && self.session.is_none() {
                entry.observe(observation, SystemTime::now());
                self.updates.readings = true;
            }
            return;
        }
        if let Observation::Moved(address) = observation {
            self.moved(index, address);
            return;
        }
        let presence = matches!(observation, Observation::Presence(_));
        entry.observe(observation, SystemTime::now());
        let waited_for = presence
            && entry.is_online()
            && self
                .connect_when_seen
                .as_ref()
                .is_some_and(|address| address.eq_ignore_ascii_case(&entry.known.address));
        if presence
            && self
                .remembered
                .saw_machine(&entry.known.address, entry.machine)
        {
            self.save();
        }
        self.updates.cards = true;
        if waited_for {
            self.connect(index);
        }
    }

    /// Keeps the address a device answered at once its own no longer reached it. When it cannot be
    /// kept, the watch goes back to the device's own, which is where Connect goes. It is not sent
    /// elsewhere again until the host has more news, or it would come straight back here.
    fn moved(&mut self, index: usize, address: String) {
        let entry = &mut self.hosts[index].entry;
        let from = entry.known.address.clone();
        let kept = self
            .data
            .known_hosts()
            .and_then(|mut known| Ok(known.relocate(&entry.known, &address)?));
        // Not kept without an error when another entry took the address first, or the CLI forgot
        // the device.
        if !matches!(kept, Ok(true)) {
            let (name, fingerprint) = (entry.name().to_owned(), entry.known.fingerprint);
            if let Err(error) = kept {
                self.failed(error.context(format!("could not save the new address of {name}")));
            }
            self.snapshot.addresses.remove(&fingerprint);
            self.check_again(index);
            return;
        }
        tracing::info!("{} moved from {from} to {address}", entry.name());
        entry.observe(Observation::Moved(address.clone()), SystemTime::now());
        self.remembered.moved(&from, &address);
        if let Some(waited_for) = &mut self.connect_when_seen
            && waited_for.eq_ignore_ascii_case(&from)
        {
            *waited_for = address;
        }
        self.updates.cards = true;
        self.updates.settings = true;
        self.save();
        self.look_elsewhere();
    }

    /// Tells each watch where its device last connected from. Not at an address another entry has,
    /// which may be this same device paired twice: both would end up as one.
    pub(super) fn look_elsewhere(&self) {
        for watched in &self.hosts {
            let known = &watched.entry.known;
            let address = self
                .snapshot
                .addresses
                .get(&known.fingerprint)
                .and_then(|ip| known.at(*ip))
                .filter(|address| {
                    !self
                        .entries()
                        .any(|other| other.known.address.eq_ignore_ascii_case(address))
                });
            self.connections.look_elsewhere(&watched.guard, address);
        }
    }

    /// Looks for a device afresh. The new watch has its own time to answer, and news of the old
    /// one still on its way no longer counts.
    fn check_again(&mut self, index: usize) {
        let id = self.next_id;
        self.next_id += 1;
        let watched = &mut self.hosts[index];
        let old = std::mem::replace(&mut watched.id, id);
        if let Some(session) = &mut self.session
            && session.id == old
        {
            session.id = id;
        }
        watched.guard = self.connections.watch(id, watched.entry.known.clone());
        watched.entry.check_again();
        self.updates.cards = true;
        self.look_elsewhere();
    }

    fn save(&mut self) {
        // launcher.json still holds the legacy stats setting until settings exist. A file
        // damaged while the launcher was running must also survive automatic updates.
        if !self.data.settings_path().exists() {
            return;
        }
        if let Err(error) = self
            .store
            .load()
            .and_then(|_| self.store.save(&self.remembered))
        {
            self.failed(error);
        }
    }

    pub fn open_device(&mut self, index: usize) {
        if let Some(watch) = self.hosts.get(index) {
            self.device = Some(watch.entry.known.fingerprint);
            self.page = Page::Device;
            self.reload();
        }
    }

    // A second invocation may follow a CLI edit. Initial launch already loaded the file
    // and showed any failures together with guidance on repairing it.
    pub fn connect_on_reopen(&mut self) {
        if self.page == Page::Hosts && self.reload() {
            self.connect_on_open();
        }
    }

    pub fn connect_on_open(&mut self) {
        if self.page != Page::Hosts {
            return;
        }
        self.connect_when_seen = None;
        if self.settings.general.on_open != OnOpen::ConnectLast || self.busy() {
            return;
        }
        let Some(address) = self.remembered.last_address() else {
            return;
        };
        let ready = self.hosts.iter().position(|watch| {
            watch.entry.known.address.eq_ignore_ascii_case(address)
                && watch.entry.action() == Some(Action::Connect)
                && watch.entry.is_online()
        });
        match ready {
            Some(index) => self.connect(index),
            None => self.connect_when_seen = Some(address.to_owned()),
        }
    }

    pub fn may(&self, action: Option<Action>) -> bool {
        match action {
            None => false,
            Some(Action::Disconnect) => self
                .session
                .as_ref()
                .is_some_and(|s| s.disconnect.is_some()),
            Some(_) => !self.busy(),
        }
    }

    pub fn act(&mut self, index: usize) {
        let Some(watch) = self.hosts.get(index) else {
            return;
        };
        let action = watch.entry.action();
        if !self.may(action) {
            return;
        }
        match action {
            Some(Action::Connect) => self.connect(index),
            Some(Action::Disconnect) => self.disconnect_session(),
            Some(Action::PairAgain) => {
                self.updates.pair_address = Some(watch.entry.known.address.clone());
                self.page = Page::Pair;
            }
            Some(Action::CheckAgain) => self.check_again(index),
            None => {}
        }
    }

    /// Asks the session started here to end, which `ended` answers.
    pub(super) fn disconnect_session(&mut self) {
        if let Some(disconnect) = self.session.as_mut().and_then(|s| s.disconnect.take()) {
            disconnect();
            self.updates.cards = true;
        }
    }

    fn connect(&mut self, index: usize) {
        let watched = &mut self.hosts[index];
        if self.session.is_some() || watched.entry.action() != Some(Action::Connect) {
            return;
        }
        self.connect_when_seen = None;
        let peer = watched.entry.known.clone();
        let name = watched.entry.name().to_owned();
        // The CLI may have paired a different certificate at this address since startup.
        let started = self.data.known_hosts().and_then(|known| {
            ensure!(
                known.list().iter().any(|host| {
                    host.address.eq_ignore_ascii_case(&peer.address)
                        && host.fingerprint == peer.fingerprint
                }),
                "{name} was forgotten or paired again elsewhere. Restart the launcher to connect."
            );
            self.connections.start(&peer.address)
        });
        match started {
            Ok(disconnect) => {
                let now = SystemTime::now();
                watched.entry.session_here = true;
                watched.entry.last_used = Some(now);
                self.remembered.used(&peer.address, now);
                self.session = Some(Session {
                    id: watched.id,
                    name,
                    peer,
                    disconnect: Some(disconnect),
                });
                self.updates.cards = true;
                self.updates.notice = Some(String::new());
                self.save();
            }
            Err(error) => self.session_failure(rows::capitalized(&format!("{error:#}"))),
        }
    }

    pub fn ended(&mut self, ended: Result<Report>) {
        let Some(session) = self.session.take() else {
            return;
        };
        if let Some(watch) = self.hosts.iter_mut().find(|watch| watch.id == session.id) {
            watch.entry.session_here = false;
            if let Ok(report) = &ended {
                let format = Format::from(report.stream);
                watch.entry.last_stream = Some(format);
                self.remembered.streamed(&watch.entry.known.address, format);
                self.save();
            }
        }
        self.updates.cards = true;
        let name = session.name;
        match ended {
            Ok(report) => {
                if let Some(summary) = report.summary {
                    tracing::info!("the session with {name} ended\n{summary}");
                }
                if let Some(reason) = report.reason {
                    self.session_failure(format!("The session with {name} ended: {reason}."));
                }
            }
            Err(error) => self.session_failure(rows::capitalized(&format!("{error:#}"))),
        }
        self.sessions_changed();
    }

    pub fn pair(&mut self, address: &str, pin: &str) {
        if self.pairing {
            return;
        }
        let address = address.trim();
        if address.is_empty() {
            self.updates.pair_error = Some("Enter the device's address.".into());
            return;
        }
        let Ok(pin) = pin.parse::<Pin>() else {
            self.updates.pair_error = Some("The PIN is the six digits the device shows.".into());
            return;
        };
        if !self.reload() {
            return;
        }
        self.updates.pair_error = Some(String::new());
        self.pairing = true;
        self.connections
            .pair(address.to_owned(), self.settings.host.clone(), pin);
    }

    pub fn paired(&mut self, address: &str, paired: Result<KnownHost, NetError>) {
        self.pairing = false;
        let host = match paired {
            Ok(host) => host,
            Err(error) => {
                self.updates.pair_error = Some(rows::pairing_failure(address, &error));
                return;
            }
        };
        let saved = match deskstream_client::save_pairing(&self.data, host, |peer| {
            self.host.add_paired(peer)
        }) {
            Ok(result) => result,
            Err(error) => {
                self.updates.pair_error = Some(format!("Could not save the pairing: {error:#}"));
                return;
            }
        };
        let host = saved.peer;
        self.pending.retain(|peer| {
            !peer.address.eq_ignore_ascii_case(&host.address)
                && peer.fingerprint != host.fingerprint
        });
        self.hosts.retain(|watch| {
            !watch
                .entry
                .known
                .address
                .eq_ignore_ascii_case(&host.address)
        });
        let name = host.name.clone();
        self.watch(host);
        self.updates.pair_address = Some(String::new());
        self.updates.selected = Some(i32::try_from(self.hosts.len() - 1).unwrap_or(-1));
        self.page = Page::Hosts;
        self.refresh_host();
        if let Err(error) = saved.incoming {
            self.tell(format!(
                "Paired with {name}, but could not allow it to connect back: {error:#}."
            ));
        }
    }

    pub(super) fn retry_pairings(&mut self) {
        for host in std::mem::take(&mut self.pending) {
            // A delayed notification or retry must never resurrect a revoked pairing.
            if !self
                .snapshot
                .clients()
                .iter()
                .any(|client| client.fingerprint == host.fingerprint)
            {
                continue;
            }
            let result = self
                .data
                .known_hosts()
                .and_then(|mut known| Ok(known.upsert_peer(host.clone())?));
            if let Err(error) = result {
                self.tell(format!(
                    "Paired with {}, but could not add it to your device list: {error:#}. Will retry.",
                    host.name
                ));
                self.pending.push(host);
                continue;
            }
            self.hosts.retain(|watch| {
                !watch
                    .entry
                    .known
                    .address
                    .eq_ignore_ascii_case(&host.address)
                    && watch.entry.known.fingerprint != host.fingerprint
            });
            self.watch(host);
        }
    }

    pub fn forget(&mut self, index: usize) {
        if let Some(watch) = self.hosts.get(index) {
            let peer = watch.entry.known.clone();
            self.remove(peer.fingerprint, Some(peer.address), peer.name);
        }
    }

    pub fn unpair(&mut self, fingerprint: Fingerprint) {
        if let Some(client) = self
            .snapshot
            .clients()
            .iter()
            .find(|client| client.fingerprint == fingerprint)
        {
            self.remove(fingerprint, None, client.name.clone());
        }
    }

    fn remove(&mut self, fp: Fingerprint, address: Option<String>, name: String) {
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.peer.fingerprint == fp)
        {
            self.tell(format!("End the session with {name} before removing it."));
            return;
        }
        // Only Home must check for aliases first. A Host revocation must still reach the
        // live host (disconnecting its client) even when the outgoing store is damaged.
        let mut removed = Vec::new();
        let revoke = if let Some(address) = &address {
            match self.forget_address(fp, address) {
                Ok(last) => {
                    removed.push(address.clone());
                    last
                }
                Err(error) => {
                    self.failed(error.context(format!("could not forget {name}")));
                    return;
                }
            }
        } else {
            true
        };
        if revoke {
            if let Err(error) = self.host.unpair(fp) {
                self.failed(error);
                if address.is_none() {
                    self.refresh_host();
                    return;
                }
            }
            self.pending.retain(|peer| peer.fingerprint != fp);
            if address.is_none() {
                match self
                    .data
                    .known_hosts()
                    .and_then(|mut known| Ok(known.remove_by_fingerprint(fp)?))
                {
                    Ok(addresses) => removed = addresses,
                    Err(error) => self.failed(error.context(format!("could not forget {name}"))),
                }
            }
            if self.device == Some(fp) {
                self.device = None;
                self.typed = None;
            }
            self.edit(|settings| {
                settings.devices.remove(&fp);
            });
            if let Err(error) = self.data.forget_places(fp) {
                self.failed(error);
            }
        }
        self.hosts.retain(|watch| {
            let peer = &watch.entry.known;
            peer.fingerprint != fp
                || (!revoke
                    && address
                        .as_ref()
                        .is_some_and(|a| !a.eq_ignore_ascii_case(&peer.address)))
        });
        if !removed.is_empty() {
            for address in removed {
                self.remembered.forget(&address);
            }
            self.save();
        }
        self.updates.selected = Some(-1);
        self.updates.cards = true;
        self.refresh_host();
    }

    /// Returns whether the device has no addresses left, including those paired by the CLI.
    fn forget_address(&self, fp: Fingerprint, address: &str) -> Result<bool> {
        let mut known = self.data.known_hosts()?;
        ensure!(
            !known
                .list()
                .iter()
                .any(|host| host.address.eq_ignore_ascii_case(address) && host.fingerprint != fp),
            "the device at {address} changed. Restart the launcher before forgetting it"
        );
        known.remove(address)?;
        Ok(!known.list().iter().any(|host| host.fingerprint == fp))
    }
}
