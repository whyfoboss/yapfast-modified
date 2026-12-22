//! Lightweight session-only browser-style tab state for the experimental Tabs plugin.
//!
//! Each tab stores only its destination identity, per-tab navigation history,
//! DM sub-screen state, and small derived display cache. Messages, drafts,
//! replies, staged attachments, and scroll anchors live in their canonical
//! owners (`AppState` and `Adapter::saved_scrolls`).

use super::*;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use yapfast_core::{application::Navigation, chat::ChatServer};

const MAX_CLOSED_TABS: usize = 20;
pub(super) const MAX_OPEN_TABS: usize = 32;
pub(super) const TAB_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum TabDestination {
    Room(String),
    Server(String),
    Dms,
}

#[derive(Clone, Debug)]
struct Tab {
    id: i32,
    dest: TabDestination,
    dm_screen: Option<DmScreen>,
    friends_tab: i32,
    last_room: Option<String>,
    voice_chat: bool,
    nav_back: Vec<String>,
    nav_forward: Vec<String>,
    aside: Option<String>,
    account_generation: u64,
    last_active_at: Instant,
    dormant: bool,
    cached_title: Option<SharedString>,
    cached_disambiguator: Option<SharedString>,
    cached_tooltip: Option<SharedString>,
}

impl Tab {
    fn new(
        id: i32,
        dest: TabDestination,
        dm_screen: Option<DmScreen>,
        friends_tab: i32,
        last_room: Option<String>,
        account_generation: u64,
        now: Instant,
    ) -> Self {
        Self {
            id,
            dest,
            dm_screen,
            friends_tab,
            last_room,
            voice_chat: false,
            nav_back: Vec::new(),
            nav_forward: Vec::new(),
            aside: None,
            account_generation,
            last_active_at: now,
            dormant: false,
            cached_title: None,
            cached_disambiguator: None,
            cached_tooltip: None,
        }
    }

    fn release_derived_caches(&mut self) -> usize {
        let mut released = 0usize;
        if let Some(s) = self.cached_title.take() {
            released += s.len();
        }
        if let Some(s) = self.cached_disambiguator.take() {
            released += s.len();
        }
        if let Some(s) = self.cached_tooltip.take() {
            released += s.len();
        }
        let back_excess = self.nav_back.capacity().saturating_sub(self.nav_back.len());
        if back_excess > 0 {
            self.nav_back.shrink_to_fit();
            released += back_excess * std::mem::size_of::<String>();
        }
        let fwd_excess = self
            .nav_forward
            .capacity()
            .saturating_sub(self.nav_forward.len());
        if fwd_excess > 0 {
            self.nav_forward.shrink_to_fit();
            released += fwd_excess * std::mem::size_of::<String>();
        }
        released
    }
}

#[derive(Default)]
pub(super) struct TabManager {
    tabs: Vec<Tab>,
    active: usize,
    closed: Vec<Tab>,
    next_id: i32,
    account_generation: u64,
    last_sig: u64,
    now_override: Option<Instant>,
    #[cfg(test)]
    pub(super) sync_clones: usize,
    #[cfg(test)]
    pub(super) project_rebuilds: usize,
    #[cfg(test)]
    pub(super) dormant_transitions: usize,
    #[cfg(test)]
    pub(super) wake_transitions: usize,
    #[cfg(test)]
    pub(super) released_cache_bytes: usize,
}

pub(super) enum OpenTabOutcome {
    Inserted,
    Exists,
    LimitReached,
    Invalid,
}

impl TabManager {
    fn now(&self) -> Instant {
        self.now_override.unwrap_or_else(Instant::now)
    }

    fn alloc_id(&mut self) -> i32 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    fn dm_screen_tag(screen: Option<DmScreen>) -> u8 {
        match screen {
            None => 0,
            Some(DmScreen::Friends) => 1,
            Some(DmScreen::Requests) => 2,
        }
    }

    fn current_destination(app: &Application) -> (TabDestination, Option<String>) {
        if let Some(selected) = app.state.selected.clone() {
            return (TabDestination::Room(selected.clone()), Some(selected));
        }
        match &app.state.navigation {
            Navigation::DirectMessages => (TabDestination::Dms, None),
            Navigation::Server(id) => (TabDestination::Server(id.clone()), None),
        }
    }

    fn valid_destination(app: &Application, dest: &TabDestination) -> bool {
        match dest {
            TabDestination::Dms => true,
            TabDestination::Server(id) => app.state.servers.iter().any(|s| &s.id == id),
            TabDestination::Room(id) => {
                if let Some(room) = app.state.rooms.iter().find(|r| &r.id == id) {
                    !room.locked
                } else {
                    app.state.selected.as_deref() == Some(id.as_str())
                        || app.state.aside.as_ref().is_some_and(|a| a.room == *id)
                        || app
                            .state
                            .threads
                            .iter()
                            .any(|tl| tl.room == *id || tl.archived.iter().any(|t| t.room == *id))
                }
            }
        }
    }

    fn sanitize_tab(app: &Application, tab: &mut Tab) {
        tab.nav_back
            .retain(|r| Self::valid_destination(app, &TabDestination::Room(r.clone())));
        tab.nav_forward
            .retain(|r| Self::valid_destination(app, &TabDestination::Room(r.clone())));
        if let Some(room) = tab.last_room.as_ref()
            && !Self::valid_destination(app, &TabDestination::Room(room.clone()))
        {
            tab.last_room = None;
        }
        if let Some(aside) = tab.aside.as_ref()
            && !Self::valid_destination(app, &TabDestination::Room(aside.clone()))
        {
            tab.aside = None;
        }
    }

    fn server_for_room<'a>(state: &'a AppState, room_id: &str) -> Option<&'a ChatServer> {
        state
            .servers
            .iter()
            .find(|s| s.channels.iter().any(|c| c == room_id))
            .map(|s| s.as_ref())
    }

    fn tab_snapshot_out(&mut self, app: &Application, friends_tab: i32) {
        let now = self.now();
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.last_active_at = now;
            if tab.dormant {
                tab.dormant = false;
                #[cfg(test)]
                {
                    self.wake_transitions += 1;
                }
            }
            tab.voice_chat = app.state.voice_chat;
            if tab.dest == TabDestination::Dms {
                tab.dm_screen = app.state.dm_screen;
                tab.friends_tab = friends_tab;
            }
            if tab.nav_back != app.state.nav_back {
                tab.nav_back = app.state.nav_back.clone();
                #[cfg(test)]
                {
                    self.sync_clones += 1;
                }
            }
            if tab.nav_forward != app.state.nav_forward {
                tab.nav_forward = app.state.nav_forward.clone();
                #[cfg(test)]
                {
                    self.sync_clones += 1;
                }
            }
            let aside = app.state.aside.as_ref().map(|a| a.room.as_str());
            if tab.aside.as_deref() != aside {
                tab.aside = aside.map(str::to_owned);
            }
            if let Some(sel) = app.state.selected.as_deref()
                && matches!(tab.dest, TabDestination::Server(_))
            {
                tab.last_room = Some(sel.to_owned());
            }
        }
    }

    pub(super) fn enable(&mut self, app: &Application) {
        self.closed.clear();
        self.tabs.clear();
        let account_gen = app.discord_generation();
        self.account_generation = account_gen;
        let (dest, last_room) = Self::current_destination(app);
        let id = self.alloc_id();
        let now = self.now();
        let dm_screen = if dest == TabDestination::Dms {
            app.state.dm_screen
        } else {
            None
        };
        let mut tab = Tab::new(id, dest, dm_screen, 0, last_room, account_gen, now);
        tab.voice_chat = app.state.voice_chat;
        tab.nav_back = app.state.nav_back.clone();
        tab.nav_forward = app.state.nav_forward.clone();
        tab.aside = app.state.aside.as_ref().map(|a| a.room.clone());
        self.tabs.push(tab);
        self.active = 0;
        self.last_sig = 0;
    }

    pub(super) fn disable(&mut self, app: &mut Application) {
        if let Some(tab) = self.tabs.get(self.active) {
            app.state.nav_back = tab.nav_back.clone();
            app.state.nav_forward = tab.nav_forward.clone();
        }
        self.clear_all();
    }

    pub(super) fn clear_all(&mut self) {
        self.tabs.clear();
        self.tabs.shrink_to_fit();
        self.closed.clear();
        self.closed.shrink_to_fit();
        self.active = 0;
        self.last_sig = 0;
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.tabs.len()
    }

    #[cfg(test)]
    pub(super) fn active_index(&self) -> usize {
        self.active
    }

    #[cfg(test)]
    pub(super) fn active_destination(&self) -> Option<&TabDestination> {
        self.tabs.get(self.active).map(|t| &t.dest)
    }

    #[cfg(test)]
    pub(super) fn active_dm_screen(&self) -> Option<DmScreen> {
        self.tabs.get(self.active).and_then(|t| t.dm_screen)
    }

    #[cfg(test)]
    pub(super) fn closed_len(&self) -> usize {
        self.closed.len()
    }

    #[cfg(test)]
    pub(super) fn set_now(&mut self, now: Instant) {
        self.now_override = Some(now);
    }

    #[cfg(test)]
    pub(super) fn advance_time(&mut self, delta: Duration) {
        let base = self.now();
        self.now_override = Some(base + delta);
    }

    #[cfg(test)]
    pub(super) fn is_dormant(&self, idx: usize) -> bool {
        self.tabs.get(idx).is_some_and(|t| t.dormant)
    }

    #[cfg(test)]
    pub(super) fn reset_counters(&mut self) {
        self.sync_clones = 0;
        self.project_rebuilds = 0;
        self.dormant_transitions = 0;
        self.wake_transitions = 0;
        self.released_cache_bytes = 0;
    }

    pub(super) fn next_idle_deadline(&self) -> Option<Instant> {
        let mut nearest: Option<Instant> = None;
        for (idx, tab) in self.tabs.iter().enumerate() {
            if idx == self.active || tab.dormant {
                continue;
            }
            let deadline = tab.last_active_at + TAB_IDLE_TIMEOUT;
            nearest = Some(match nearest {
                Some(best) => best.min(deadline),
                None => deadline,
            });
        }
        nearest
    }

    pub(super) fn expire_idle_tabs(&mut self) -> bool {
        let now = self.now();
        let mut changed = false;
        for (idx, tab) in self.tabs.iter_mut().enumerate() {
            if idx == self.active || tab.dormant {
                continue;
            }
            if now.saturating_duration_since(tab.last_active_at) >= TAB_IDLE_TIMEOUT {
                tab.dormant = true;
                let released = tab.release_derived_caches();
                #[cfg(test)]
                {
                    self.dormant_transitions += 1;
                    self.released_cache_bytes += released;
                }
                let _ = released;
                changed = true;
            }
        }
        changed
    }

    /// Returns `true` if the previously active tab was removed during retention,
    /// meaning the caller must activate the surviving replacement tab without
    /// overwriting it with the stale application destination.
    pub(super) fn sync_from_app(
        &mut self,
        app: &Application,
        friends_tab: i32,
        reset: bool,
    ) -> bool {
        let account_gen = app.discord_generation();
        if reset || account_gen != self.account_generation {
            self.enable(app);
            return false;
        }
        if self.tabs.is_empty() {
            self.enable(app);
            return false;
        }
        let prev_active_id = self.tabs.get(self.active).map(|t| t.id);
        self.tabs.retain(|tab| {
            tab.account_generation == account_gen && Self::valid_destination(app, &tab.dest)
        });
        if self.tabs.is_empty() {
            self.enable(app);
            return false;
        }
        self.closed.retain(|tab| {
            tab.account_generation == account_gen && Self::valid_destination(app, &tab.dest)
        });
        let active_pos = prev_active_id.and_then(|id| self.tabs.iter().position(|t| t.id == id));
        let Some(pos) = active_pos else {
            self.active = self.active.min(self.tabs.len() - 1);
            self.last_sig = 0;
            return true;
        };
        self.active = pos;

        let (dest, last_room) = Self::current_destination(app);
        let now = self.now();
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.last_active_at = now;
            if tab.dormant {
                tab.dormant = false;
                #[cfg(test)]
                {
                    self.wake_transitions += 1;
                }
            }
            let follow_room_on_server = matches!(
                (&tab.dest, &dest),
                (TabDestination::Server(sid), TabDestination::Room(rid))
                    if Self::server_for_room(&app.state, rid).is_some_and(|s| s.id == *sid)
            );
            if follow_room_on_server {
                if tab.last_room != last_room {
                    tab.last_room = last_room;
                }
            } else {
                if tab.dest != dest {
                    tab.dest = dest;
                }
                if tab.last_room != last_room {
                    tab.last_room = last_room;
                }
            }
            if tab.dest == TabDestination::Dms {
                tab.dm_screen = app.state.dm_screen;
                tab.friends_tab = friends_tab;
            }
            tab.voice_chat = app.state.voice_chat;
            if tab.nav_back != app.state.nav_back {
                tab.nav_back = app.state.nav_back.clone();
                #[cfg(test)]
                {
                    self.sync_clones += 1;
                }
            }
            if tab.nav_forward != app.state.nav_forward {
                tab.nav_forward = app.state.nav_forward.clone();
                #[cfg(test)]
                {
                    self.sync_clones += 1;
                }
            }
            let aside = app.state.aside.as_ref().map(|a| a.room.as_str());
            if tab.aside.as_deref() != aside {
                tab.aside = aside.map(str::to_owned);
            }
        }
        false
    }

    pub(super) fn open_background(
        &mut self,
        dest: TabDestination,
        app: &Application,
    ) -> OpenTabOutcome {
        let account_gen = app.discord_generation();
        if !Self::valid_destination(app, &dest) {
            return OpenTabOutcome::Invalid;
        }
        if self.tabs.is_empty() {
            self.enable(app);
        }
        if self.tabs.iter().any(|t| t.dest == dest) {
            return OpenTabOutcome::Exists;
        }
        if self.tabs.len() >= MAX_OPEN_TABS {
            return OpenTabOutcome::LimitReached;
        }
        let id = self.alloc_id();
        let insert_at = (self.active + 1).min(self.tabs.len());
        let dm_screen = (dest == TabDestination::Dms).then_some(DmScreen::Friends);
        self.tabs.insert(
            insert_at,
            Tab::new(id, dest, dm_screen, 0, None, account_gen, self.now()),
        );
        self.last_sig = 0;
        OpenTabOutcome::Inserted
    }

    pub(super) fn destination_from_id(app: &Application, id: &str) -> TabDestination {
        if app.state.servers.iter().any(|s| s.id == id) {
            TabDestination::Server(id.to_owned())
        } else {
            TabDestination::Room(id.to_owned())
        }
    }

    pub(super) fn reorder(&mut self, from: usize, to: usize) -> bool {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return false;
        }
        let active_id = self.tabs.get(self.active).map(|t| t.id);
        let moved = self.tabs.remove(from);
        self.tabs.insert(to, moved);
        if let Some(id) = active_id
            && let Some(pos) = self.tabs.iter().position(|t| t.id == id)
        {
            self.active = pos;
        }
        self.last_sig = 0;
        true
    }

    fn fingerprint(&self, state: &AppState) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.active.hash(&mut h);
        i18n::is_ru().hash(&mut h);
        self.tabs.len().hash(&mut h);
        let active_voice_room = if state.voice.active() {
            state.voice.room.as_deref()
        } else {
            None
        };
        active_voice_room.hash(&mut h);
        for tab in &self.tabs {
            tab.id.hash(&mut h);
            tab.dest.hash(&mut h);
            Self::dm_screen_tag(tab.dm_screen).hash(&mut h);
            match &tab.dest {
                TabDestination::Dms => {
                    let mut unread = false;
                    let mut mentions = 0u64;
                    for r in &state.rooms {
                        if r.direct && !r.muted {
                            if r.unread > 0 || r.mentions > 0 {
                                unread = true;
                            }
                            mentions = mentions.saturating_add(r.mentions);
                        }
                    }
                    unread.hash(&mut h);
                    mentions.hash(&mut h);
                }
                TabDestination::Server(id) => {
                    if let Some(srv) = state.servers.iter().find(|s| &s.id == id) {
                        srv.name.hash(&mut h);
                        srv.muted.hash(&mut h);
                        let mut unread = false;
                        let mut mentions = 0u64;
                        if !srv.muted {
                            for r in &state.rooms {
                                if !r.muted && srv.channels.iter().any(|c| c == &r.id) {
                                    if r.unread > 0 || r.mentions > 0 {
                                        unread = true;
                                    }
                                    mentions = mentions.saturating_add(r.mentions);
                                }
                            }
                        }
                        unread.hash(&mut h);
                        mentions.hash(&mut h);
                    }
                }
                TabDestination::Room(id) => {
                    if let Some(room) = state.rooms.iter().find(|r| &r.id == id) {
                        room.name.hash(&mut h);
                        room.muted.hash(&mut h);
                        (!room.muted && (room.unread > 0 || room.mentions > 0)).hash(&mut h);
                        (if room.muted { 0 } else { room.mentions }).hash(&mut h);
                        room.voice.hash(&mut h);
                        room.direct.hash(&mut h);
                        if !room.direct
                            && let Some(srv) = Self::server_for_room(state, id)
                        {
                            srv.name.hash(&mut h);
                        }
                    } else if let Some(thread) = state
                        .threads
                        .iter()
                        .flat_map(|tl| tl.archived.iter())
                        .find(|t| &t.room == id)
                    {
                        thread.name.hash(&mut h);
                    }
                }
            }
        }
        h.finish()
    }

    pub(super) fn project_rows(&mut self, state: &AppState) -> Option<(Vec<TabRow>, i32)> {
        let sig = self.fingerprint(state);
        if sig == self.last_sig {
            return None;
        }
        self.last_sig = sig;
        #[cfg(test)]
        {
            self.project_rebuilds += 1;
        }

        let rooms_by_id: HashMap<&str, &yapfast_core::chat::ChatRoom> = state
            .rooms
            .iter()
            .map(|r| (r.id.as_str(), r.as_ref()))
            .collect();
        let servers_by_id: HashMap<&str, &ChatServer> = state
            .servers
            .iter()
            .map(|s| (s.id.as_str(), s.as_ref()))
            .collect();
        let mut dm_unread = false;
        let mut dm_mentions = 0u64;
        for r in &state.rooms {
            if r.direct && !r.muted {
                if r.unread > 0 || r.mentions > 0 {
                    dm_unread = true;
                }
                dm_mentions = dm_mentions.saturating_add(r.mentions);
            }
        }

        struct ResolvedTab {
            id: i32,
            kind: i32,
            title: String,
            server_name: Option<String>,
            unread: bool,
            mentions: u64,
            voice_active: bool,
        }
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut resolved: Vec<ResolvedTab> = Vec::with_capacity(self.tabs.len());
        for tab in &self.tabs {
            let (kind, title, server_name, unread, mentions, voice_active) = match &tab.dest {
                TabDestination::Dms => {
                    let title = match tab.dm_screen {
                        Some(DmScreen::Friends) => i18n::tr("Friends", "Друзья"),
                        Some(DmScreen::Requests) => i18n::tr("Message Requests", "Запросы"),
                        None => i18n::tr("Direct Messages", "Личные сообщения"),
                    };
                    (4, title.to_owned(), None, dm_unread, dm_mentions, false)
                }
                TabDestination::Server(id) => {
                    let srv = servers_by_id.get(id.as_str()).copied();
                    let name = srv.map_or_else(|| id.clone(), |s| s.name.clone());
                    let mut unread = false;
                    let mut mentions = 0u64;
                    if let Some(s) = srv
                        && !s.muted
                    {
                        for ch_id in &s.channels {
                            if let Some(r) = rooms_by_id.get(ch_id.as_str())
                                && !r.muted
                            {
                                if r.unread > 0 || r.mentions > 0 {
                                    unread = true;
                                }
                                mentions = mentions.saturating_add(r.mentions);
                            }
                        }
                    }
                    (4, name, None, unread, mentions, false)
                }
                TabDestination::Room(id) => {
                    if let Some(room) = rooms_by_id.get(id.as_str()).copied() {
                        let srv = if room.direct {
                            None
                        } else {
                            Self::server_for_room(state, id).map(|s| s.name.clone())
                        };
                        let kind = if room.voice {
                            2
                        } else if room.direct {
                            1
                        } else {
                            0
                        };
                        let voice_active = room.voice
                            && state.voice.active()
                            && state.voice.room.as_deref() == Some(id.as_str());
                        let unread = !room.muted && (room.unread > 0 || room.mentions > 0);
                        let mentions = if room.muted { 0 } else { room.mentions };
                        (kind, room.name.clone(), srv, unread, mentions, voice_active)
                    } else if let Some(thread) = state
                        .threads
                        .iter()
                        .flat_map(|tl| tl.archived.iter())
                        .find(|t| &t.room == id)
                    {
                        (3, thread.name.clone(), None, false, 0, false)
                    } else if state.aside.as_ref().is_some_and(|a| a.room == *id) {
                        (3, id.clone(), None, false, 0, false)
                    } else {
                        (0, id.clone(), None, false, 0, false)
                    }
                }
            };
            *counts.entry(title.to_lowercase()).or_insert(0) += 1;
            resolved.push(ResolvedTab {
                id: tab.id,
                kind,
                title,
                server_name,
                unread,
                mentions,
                voice_active,
            });
        }

        let mut rows: Vec<TabRow> = Vec::with_capacity(resolved.len());
        for (
            idx,
            ResolvedTab {
                id,
                kind,
                title,
                server_name,
                unread,
                mentions,
                voice_active,
            },
        ) in resolved.into_iter().enumerate()
        {
            let duplicate = counts.get(&title.to_lowercase()).copied().unwrap_or(0) >= 2;
            let disambiguator: SharedString = if duplicate {
                server_name.clone().unwrap_or_default().into()
            } else {
                SharedString::default()
            };
            let tooltip: SharedString = match (&server_name, kind) {
                (Some(server), 2) | (Some(server), 3) => format!("{title} — {server}").into(),
                (Some(server), _) => format!("#{title} — {server}").into(),
                (None, 1) => format!("@{title}").into(),
                _ => title.clone().into(),
            };
            let title_shared: SharedString = title.into();
            if let Some(tab) = self.tabs.get_mut(idx)
                && !tab.dormant
            {
                tab.cached_title = Some(title_shared.clone());
                tab.cached_disambiguator = Some(disambiguator.clone());
                tab.cached_tooltip = Some(tooltip.clone());
            }
            rows.push(TabRow {
                id,
                title: title_shared,
                disambiguator,
                tooltip,
                kind,
                active: idx == self.active,
                unread,
                mentions: i32::try_from(mentions).unwrap_or(i32::MAX),
                voice_active,
            });
        }
        Some((rows, self.active as i32))
    }
}

impl Adapter {
    fn show_tab_limit_notice(&mut self, window: &YapfastWindow) {
        let msg = super::i18n::tr(
            "Tab limit reached (32). Close a tab first.",
            "Достигнут лимит вкладок (32). Сначала закройте одну из вкладок.",
        );
        self.show_local_notice(window, msg.to_owned(), 4);
    }

    pub(super) fn schedule_tab_idle_timer(&mut self, window: &YapfastWindow) {
        if !self.layout.tabs_plugin {
            self.tab_idle_deadline = None;
            self.tab_idle_timer.stop();
            return;
        }
        let deadline = self.tabs.next_idle_deadline();
        if deadline == self.tab_idle_deadline
            && (deadline.is_none() || self.tab_idle_timer.running())
        {
            return;
        }
        let Some(deadline) = deadline else {
            self.tab_idle_deadline = None;
            self.tab_idle_timer.stop();
            return;
        };
        let delay = deadline.saturating_duration_since(self.tabs.now());
        self.tab_idle_deadline = Some(deadline);
        let weak_adapter = self.weak.clone();
        let weak_window = window.as_weak();
        self.tab_idle_timer
            .start(slint::TimerMode::SingleShot, delay, move || {
                let (Some(adapter), Some(window)) = (weak_adapter.upgrade(), weak_window.upgrade())
                else {
                    return;
                };
                let mut ad = adapter.borrow_mut();
                ad.tab_idle_deadline = None;
                ad.tabs.expire_idle_tabs();
                ad.schedule_tab_idle_timer(&window);
            });
    }

    fn apply_active_tab_state(&mut self, window: &YapfastWindow) {
        let Some((dest, dm_screen, friends_tab, last_room, voice_chat, mut back, mut fwd, aside)) =
            self.tabs.tabs.get_mut(self.tabs.active).map(|tab| {
                tab.last_active_at = self.tabs.now_override.unwrap_or_else(Instant::now);
                if tab.dormant {
                    tab.dormant = false;
                    #[cfg(test)]
                    {
                        self.tabs.wake_transitions += 1;
                    }
                }
                TabManager::sanitize_tab(&self.app, tab);
                (
                    tab.dest.clone(),
                    tab.dm_screen,
                    tab.friends_tab,
                    tab.last_room.clone(),
                    tab.voice_chat,
                    tab.nav_back.clone(),
                    tab.nav_forward.clone(),
                    tab.aside.clone(),
                )
            })
        else {
            return;
        };
        back.retain(|r| TabManager::valid_destination(&self.app, &TabDestination::Room(r.clone())));
        fwd.retain(|r| TabManager::valid_destination(&self.app, &TabDestination::Room(r.clone())));
        self.app.state.nav_back = back;
        self.app.state.nav_forward = fwd;
        let mut effects = match dest {
            TabDestination::Dms => {
                window.set_friends_tab(friends_tab);
                window.set_friends_all(friends_tab == 1);
                if let Some(screen) = dm_screen {
                    self.app.open_dm_screen_without_history(screen)
                } else {
                    self.app
                        .navigate_without_history(Navigation::DirectMessages)
                }
            }
            TabDestination::Server(id) => {
                if let Some(room_id) = last_room.filter(|r| {
                    TabManager::valid_destination(&self.app, &TabDestination::Room(r.clone()))
                }) {
                    self.app.open_without_history(room_id, voice_chat)
                } else {
                    self.app.navigate_without_history(Navigation::Server(id))
                }
            }
            TabDestination::Room(room_id) => self.app.open_without_history(room_id, voice_chat),
        };
        match aside {
            Some(aside_id) => {
                if self.app.state.aside.as_ref().map(|a| a.room.as_str()) != Some(aside_id.as_str())
                    && TabManager::valid_destination(
                        &self.app,
                        &TabDestination::Room(aside_id.clone()),
                    )
                {
                    effects.extend(self.app.dispatch(Action::OpenAside(aside_id)));
                }
            }
            None => {
                if self.app.state.aside.is_some() {
                    effects.extend(self.app.dispatch(Action::CloseAside));
                }
            }
        }
        self.execute(effects);
        self.tabs.last_sig = 0;
        self.schedule_tab_idle_timer(window);
        self.refresh(window);
    }

    pub(super) fn sync_tabs(&mut self, window: &YapfastWindow, reset: bool) {
        if !self.layout.tabs_plugin {
            if !self.tabs.tabs.is_empty() || !self.tabs.closed.is_empty() {
                self.tabs.clear_all();
                self.tab_idle_deadline = None;
                self.tab_idle_timer.stop();
                update_model(&self.models.open_tabs, Vec::new());
                window.set_active_tab_index(-1);
            }
            return;
        }
        let friends_tab = window.get_friends_tab();
        let active_removed = self.tabs.sync_from_app(&self.app, friends_tab, reset);
        if active_removed {
            self.apply_active_tab_state(window);
            return;
        }
        self.push_tabs(window);
        self.schedule_tab_idle_timer(window);
    }

    pub(super) fn push_tabs(&mut self, window: &YapfastWindow) {
        if let Some((rows, active)) = self.tabs.project_rows(&self.app.state) {
            update_model(&self.models.open_tabs, rows);
            window.set_active_tab_index(active);
        }
    }

    pub(super) fn activate_tab(&mut self, window: &YapfastWindow, idx: usize) {
        if !self.layout.tabs_plugin || idx >= self.tabs.tabs.len() {
            return;
        }
        if idx == self.tabs.active {
            return;
        }
        self.save_leaving_scroll(window);
        self.tabs
            .tab_snapshot_out(&self.app, window.get_friends_tab());
        self.tabs.active = idx;
        self.apply_active_tab_state(window);
    }

    pub(super) fn open_background_tab(&mut self, window: &YapfastWindow, dest: TabDestination) {
        if !self.layout.tabs_plugin {
            return;
        }
        match self.tabs.open_background(dest, &self.app) {
            OpenTabOutcome::Inserted => {
                self.push_tabs(window);
                self.schedule_tab_idle_timer(window);
            }
            OpenTabOutcome::LimitReached => {
                self.show_tab_limit_notice(window);
            }
            OpenTabOutcome::Exists | OpenTabOutcome::Invalid => {}
        }
    }

    pub(super) fn open_new_friends_tab(&mut self, window: &YapfastWindow) {
        if !self.layout.tabs_plugin {
            return;
        }
        if self.tabs.tabs.is_empty() {
            self.tabs.enable(&self.app);
        }
        if self.tabs.tabs.len() >= MAX_OPEN_TABS {
            self.show_tab_limit_notice(window);
            return;
        }
        self.save_leaving_scroll(window);
        self.tabs
            .tab_snapshot_out(&self.app, window.get_friends_tab());
        let id = self.tabs.alloc_id();
        let now = self.tabs.now();
        self.tabs.tabs.push(Tab::new(
            id,
            TabDestination::Dms,
            Some(DmScreen::Friends),
            0,
            None,
            self.app.discord_generation(),
            now,
        ));
        self.tabs.active = self.tabs.tabs.len() - 1;
        if self.app.state.switcher.is_some() {
            let eff = self.app.dispatch(Action::CloseSwitcher);
            self.execute(eff);
        }
        self.apply_active_tab_state(window);
    }

    pub(super) fn close_tab(&mut self, window: &YapfastWindow, idx: usize) {
        if !self.layout.tabs_plugin || idx >= self.tabs.tabs.len() {
            return;
        }
        let closing_active = idx == self.tabs.active;
        if closing_active {
            self.save_leaving_scroll(window);
            self.tabs
                .tab_snapshot_out(&self.app, window.get_friends_tab());
        }
        if self.tabs.tabs.len() == 1 {
            // Closing the last tab pushes its snapshot and opens a fresh Friends -> Online tab.
            let removed = self.tabs.tabs.remove(0);
            self.tabs.closed.push(removed);
            if self.tabs.closed.len() > MAX_CLOSED_TABS {
                self.tabs.closed.remove(0);
            }
            let id = self.tabs.alloc_id();
            self.tabs.tabs.push(Tab::new(
                id,
                TabDestination::Dms,
                Some(DmScreen::Friends),
                0,
                None,
                self.app.discord_generation(),
                self.tabs.now(),
            ));
            self.tabs.active = 0;
            self.apply_active_tab_state(window);
            return;
        }
        let removed = self.tabs.tabs.remove(idx);
        self.tabs.closed.push(removed);
        if self.tabs.closed.len() > MAX_CLOSED_TABS {
            self.tabs.closed.remove(0);
        }
        if !closing_active {
            if idx < self.tabs.active {
                self.tabs.active -= 1;
            }
            self.tabs.last_sig = 0;
            self.push_tabs(window);
            self.schedule_tab_idle_timer(window);
            return;
        }
        let next = if idx < self.tabs.tabs.len() {
            idx
        } else {
            self.tabs.tabs.len() - 1
        };
        self.tabs.active = next;
        self.apply_active_tab_state(window);
    }

    pub(super) fn cycle_tab(&mut self, window: &YapfastWindow, forward: bool) {
        let len = self.tabs.tabs.len();
        if !self.layout.tabs_plugin || len <= 1 {
            return;
        }
        let next = if forward {
            (self.tabs.active + 1) % len
        } else {
            (self.tabs.active + len - 1) % len
        };
        self.activate_tab(window, next);
    }

    pub(super) fn reopen_closed_tab(&mut self, window: &YapfastWindow) {
        if !self.layout.tabs_plugin {
            return;
        }
        if self.tabs.tabs.len() >= MAX_OPEN_TABS {
            self.show_tab_limit_notice(window);
            return;
        }
        let account_gen = self.app.discord_generation();
        while let Some(mut tab) = self.tabs.closed.pop() {
            if tab.account_generation == account_gen
                && TabManager::valid_destination(&self.app, &tab.dest)
            {
                TabManager::sanitize_tab(&self.app, &mut tab);
                tab.id = self.tabs.alloc_id();
                tab.last_active_at = self.tabs.now();
                tab.dormant = false;
                tab.cached_title = None;
                tab.cached_disambiguator = None;
                tab.cached_tooltip = None;
                self.save_leaving_scroll(window);
                self.tabs
                    .tab_snapshot_out(&self.app, window.get_friends_tab());
                let insert_at = (self.tabs.active + 1).min(self.tabs.tabs.len());
                self.tabs.tabs.insert(insert_at, tab);
                self.tabs.active = insert_at;
                self.apply_active_tab_state(window);
                return;
            }
        }
    }
}
