//! The member lists Yapfast shows beside a channel: the one on screen, those
//! kept for channels shown lately, and the subscriptions that bring them.

use std::{
    collections::{HashMap, HashSet},
    pin::Pin,
    sync::{Arc, RwLock},
};

use anyhow::Result;
use serde_json::Value;
use tokio::{
    sync::{broadcast, watch},
    time::{Duration, Instant, Sleep},
};

use super::{Live, Snapshot, tracker::Tracker};
use crate::{
    cache,
    event::Event,
    gateway::{Dispatch, Gateway},
    member_list,
    member_list::{ListedMember, MemberList, Presence},
    message::Names,
    ready::PRIVATE,
};

/// Member lists kept for channels shown again.
const LISTS: usize = 10;
/// How long a member list Discord sent stands without asking again. A list
/// Discord still sends stays current however old.
const LIST_FRESH: Duration = Duration::from_secs(10 * 60);

pub(super) struct MemberLists {
    live: broadcast::Sender<Live>,
    names: Arc<RwLock<Names>>,
    /// Servers with a channel on screen, subscribed again after reconnecting.
    viewing: HashSet<String>,
    /// The server currently on screen (including when a voice channel, forum,
    /// or locked channel is selected with no text member list).
    active_guild: Option<String>,
    /// Servers for which Opcode 43 `REQUEST_CHANNEL_INFO` has been sent during
    /// the current gateway session.
    channel_info_asked: HashSet<String>,
    /// The server and channel whose member list is on screen.
    listing: Option<(String, String)>,
    /// The group DM on screen, whose members Yapfast lists itself.
    group: Option<String>,
    /// Member lists of channels shown lately, newest last, to show again at
    /// once while Discord sends them afresh.
    kept: Vec<Arc<MemberList>>,
    /// The member list of the channel on screen, while connected.
    shown: Option<Arc<MemberList>>,
    /// The readers each server's subscription lists, while connected.
    subscribed: HashMap<String, String>,
    /// Row slices currently subscribed per guild for member pagination.
    subscribed_ranges: HashMap<String, Vec<(usize, usize)>>,
    /// When the list on screen goes stale, unless Discord still sends it.
    stale: Pin<Box<Sleep>>,
    /// This account's presence as it last told Discord, which its row
    /// shows: Discord lists it online even while it's invisible.
    own: Presence,
    /// This account's confirmed activities and subline from Discord's sessions.
    own_activities: Option<crate::activity::Activities>,
    own_activity: Option<String>,
}

impl MemberLists {
    pub(super) fn new(
        kept: Vec<MemberList>,
        live: broadcast::Sender<Live>,
        names: Arc<RwLock<Names>>,
        own: Presence,
    ) -> Self {
        let mut kept: Vec<Arc<MemberList>> = kept.into_iter().map(Arc::new).collect();
        if kept.len() > LISTS {
            let drop_count = kept.len() - LISTS;
            kept.drain(..drop_count);
            kept.shrink_to_fit();
            cache::keep_lists(kept.clone());
        }
        Self {
            live,
            names,
            viewing: HashSet::new(),
            active_guild: None,
            channel_info_asked: HashSet::new(),
            listing: None,
            group: None,
            kept,
            shown: None,
            subscribed: HashMap::new(),
            subscribed_ranges: HashMap::new(),
            stale: Box::pin(tokio::time::sleep(LIST_FRESH)),
            own,
            own_activities: None,
            own_activity: None,
        }
    }

    /// Shows this account's row with the presence Discord confirmed for this account.
    pub(super) fn own_presence(&mut self, tracker: &Tracker, presence: &Value) {
        let status = Presence::parse(presence);
        let activities = presence.get("activities").map(crate::activity::activities);
        let activity = presence
            .get("activities")
            .and_then(crate::member_list::activity);
        if self.own != status || self.own_activities != activities || self.own_activity != activity
        {
            self.own = status;
            self.own_activities = activities;
            self.own_activity = activity;
            self.publish(tracker);
            self.publish_group(tracker);
        }
    }

    /// The channel whose member list is on screen, and how many people can
    /// read it, as [`Snapshot::listed`].
    pub(super) fn listed(&self) -> Option<(String, u64)> {
        self.shown
            .as_ref()
            .and_then(|list| Some((list.channel().to_owned(), list.count()?)))
    }

    /// Online members count reported by the active list's groups.
    pub(super) fn listed_online(&self) -> Option<(String, u64)> {
        self.shown
            .as_ref()
            .and_then(|list| Some((list.channel().to_owned(), list.online_count()?)))
    }

    /// Picks up the list on screen in a new session, which has no
    /// subscriptions: the active server/channel goes first, followed by other
    /// viewed servers.
    pub(super) async fn connect(&mut self, tracker: &Tracker, gateway: &mut Gateway) -> Result<()> {
        self.shown = self.listing.clone().map(|(guild, channel)| {
            let readers = tracker.readers(&guild, &channel);
            self.take(&guild, &channel, &readers)
        });
        self.subscribed.clear();
        self.subscribed_ranges.clear();
        self.channel_info_asked.clear();
        let active_list = self
            .shown
            .as_ref()
            .filter(|list| self.viewing.contains(list.guild()))
            .map(|list| {
                (
                    list.guild().to_owned(),
                    list.readers().to_owned(),
                    list.channel().to_owned(),
                )
            });
        let active_id = if let Some((guild, readers, channel)) = &active_list {
            self.subscribed.insert(guild.clone(), readers.clone());
            self.subscribed_ranges
                .insert(guild.clone(), vec![(0, member_list::ROWS - 1)]);
            gateway.subscribe(guild, Some(channel.as_str())).await?;
            gateway.request_channel_info(guild).await?;
            self.channel_info_asked.insert(guild.clone());
            Some(guild.clone())
        } else if let Some(guild) = self.active_guild.clone() {
            gateway.subscribe(&guild, None).await?;
            gateway.request_channel_info(&guild).await?;
            self.channel_info_asked.insert(guild.clone());
            self.viewing.insert(guild.clone());
            Some(guild)
        } else {
            None
        };
        // Subscribe only to the active server on reconnect; other previously
        // visited servers re-subscribe lazily if the user opens them again.
        self.viewing
            .retain(|guild| active_id.as_deref() == Some(guild.as_str()));
        self.stale.as_mut().reset(Instant::now() + LIST_FRESH);
        Ok(())
    }

    pub(super) fn active_guild(&self) -> Option<&str> {
        self.active_guild.as_deref()
    }

    /// Re-requests ephemeral channel info (voice start times & statuses) for the
    /// active server after a gateway RESUME or once voice states arrive.
    pub(super) async fn refresh_channel_info(
        &mut self,
        gateway: &mut Gateway,
        force: bool,
    ) -> Result<()> {
        if force {
            self.channel_info_asked.clear();
        }
        let Some(guild) = self.active_guild.clone() else {
            return Ok(());
        };
        if force || self.channel_info_asked.insert(guild.clone()) {
            self.channel_info_asked.insert(guild.clone());
            gateway.request_channel_info(&guild).await?;
        }
        Ok(())
    }

    /// Removes all subscriptions and cached member lists for a guild that
    /// this account left or lost access to.
    pub(super) fn guild_deleted(&mut self, guild: &str) {
        self.viewing.remove(guild);
        self.channel_info_asked.remove(guild);
        if self.active_guild.as_deref() == Some(guild) {
            self.active_guild = None;
        }
        self.subscribed.remove(guild);
        self.subscribed_ranges.remove(guild);
        self.kept.retain(|list| list.guild() != guild);
        if self
            .shown
            .as_ref()
            .is_some_and(|list| list.guild() == guild)
        {
            self.shown = None;
        }
        if self
            .listing
            .as_ref()
            .is_some_and(|(listed_guild, _)| listed_guild == guild)
        {
            self.listing = None;
        }
    }

    /// Drops what only a session had. The list on screen is kept with the
    /// others, so the next session, or the saved account while offline,
    /// shows it again at once.
    pub(super) fn disconnected(&mut self) {
        if let Some(list) = self.shown.take() {
            self.keep(list);
        }
        self.subscribed.clear();
        self.subscribed_ranges.clear();
        self.channel_info_asked.clear();
    }

    /// Notes a channel on screen while Discord can't be told, and shows the
    /// member list kept for it. With [`PRIVATE`] as the server, notes the
    /// group DM on screen.
    pub(super) fn view_offline(
        &mut self,
        snapshots: &watch::Sender<Arc<Snapshot>>,
        guild: String,
        channel: Option<String>,
    ) {
        if guild == PRIVATE {
            self.active_guild = None;
            self.group = channel;
            return;
        }
        self.active_guild = Some(guild.clone());
        if let Some(channel) = channel {
            self.show_kept(snapshots, &guild, &channel);
            self.listing = Some((guild.clone(), channel));
        } else {
            self.listing = None;
        }
        self.group = None;
        self.viewing.insert(guild);
    }

    /// Tells Discord a server's channel is on screen, and shows its member
    /// list, at once when one is kept for it. With [`PRIVATE`] as the
    /// server, shows the group DM's members. Returns whether the list on
    /// screen changed, and with it the count [`Self::listed`] gives.
    pub(super) async fn view(
        &mut self,
        tracker: &Tracker,
        gateway: &mut Gateway,
        guild: String,
        channel: Option<String>,
    ) -> Result<bool> {
        if guild == PRIVATE {
            self.active_guild = None;
            self.group = channel;
            self.publish_group(tracker);
            return Ok(false);
        }
        self.group = None;
        self.active_guild = Some(guild.clone());
        let new = self.viewing.insert(guild.clone());
        let need_info = self.channel_info_asked.insert(guild.clone());
        let Some(channel) = channel else {
            if new {
                gateway.subscribe(&guild, None).await?;
            }
            if need_info {
                gateway.request_channel_info(&guild).await?;
            }
            return Ok(false);
        };
        self.listing = Some((guild.clone(), channel.clone()));
        let readers = tracker.readers(&guild, &channel);
        match self.shown.as_mut() {
            // Channels with the same readers share a list.
            Some(list) if list.guild() == guild && list.readers() == readers => {
                Arc::make_mut(list).show_for(&channel);
            }
            _ => {
                let list = self.take(&guild, &channel, &readers);
                if let Some(previous) = self.shown.replace(list) {
                    self.keep(previous);
                }
            }
        }
        // Shown at once from the cache, until Discord's sync.
        if self.shown.as_deref().is_some_and(MemberList::synced) {
            self.publish(tracker);
        }
        let sent = self.refresh(gateway).await;
        if new && !self.subscribed.contains_key(&guild) {
            gateway.subscribe(&guild, None).await?;
        }
        if need_info {
            gateway.request_channel_info(&guild).await?;
        }
        sent.map(|()| true)
    }

    /// Whether the list on screen is one Discord doesn't send, so it goes
    /// stale.
    pub(super) fn unsent(&self) -> bool {
        self.shown.as_ref().is_some_and(|list| {
            self.subscribed
                .get(list.guild())
                .is_none_or(|readers| readers != list.readers())
        })
    }

    /// Waits until the list on screen went stale without Discord sending it.
    pub(super) async fn went_stale(&mut self) {
        self.stale.as_mut().await;
    }

    /// Asks Discord for the member list on screen, unless Discord already
    /// sends it or sent it within [`LIST_FRESH`]; then it's asked for when
    /// it's due.
    pub(super) async fn refresh(&mut self, gateway: &mut Gateway) -> Result<()> {
        let Some(list) = self.shown.as_mut() else {
            return Ok(());
        };
        if self
            .subscribed
            .get(list.guild())
            .is_some_and(|readers| readers == list.readers())
        {
            return Ok(());
        }
        if list.heard_within(LIST_FRESH)
            && let Some(at) = list.stale_at(LIST_FRESH)
        {
            self.stale.as_mut().reset(at.into());
            return Ok(());
        }
        self.subscribed
            .insert(list.guild().to_owned(), list.readers().to_owned());
        let initial = vec![(0, member_list::ROWS - 1)];
        self.subscribed_ranges
            .insert(list.guild().to_owned(), initial.clone());
        gateway
            .subscribe_ranges(list.guild(), list.channel(), &initial)
            .await
    }

    /// Requests additional member-list `[start, end]` row pages beyond the initial 100
    /// rows when the UI scrolls near or past the currently loaded rows, or when an earlier
    /// middle slice is still `Row::Unknown`. Lists larger than `MAX_ROWS` cap pagination at
    /// `MAX_ROWS` rows cleanly.
    pub(super) async fn member_range(
        &mut self,
        tracker: &Tracker,
        gateway: &mut Gateway,
        guild: &str,
        channel: &str,
        start: usize,
        end: usize,
    ) -> Result<()> {
        let Some(list) = self.shown.as_ref() else {
            return Ok(());
        };
        let readers = tracker.readers(guild, channel);
        if list.guild() != guild || list.readers() != readers || !list.synced() {
            return Ok(());
        }
        let Some(ranges) = plan_member_ranges(list, start, end) else {
            return Ok(());
        };
        if self.subscribed_ranges.get(guild) == Some(&ranges) {
            return Ok(());
        }
        let list_channel = list.channel().to_owned();
        self.subscribed.insert(guild.to_owned(), readers);
        self.subscribed_ranges
            .insert(guild.to_owned(), ranges.clone());
        gateway
            .subscribe_ranges(guild, &list_channel, &ranges)
            .await
    }

    /// Takes in a member list update, for the list on screen or one kept;
    /// returns whether the count on screen changed.
    pub(super) fn update(&mut self, tracker: &Tracker, data: &Value) -> bool {
        let mut names = self
            .names
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut changed, mut counted) = (false, false);
        if let Some(list) = self.shown.as_mut() {
            let count = list.count();
            let online = list.online_count();
            changed = Arc::make_mut(list).apply(data, &mut names);
            counted = list.count() != count || list.online_count() != online;
        }
        // Or a list kept from before, which Discord still sends.
        if !changed {
            for kept in &mut self.kept {
                if Arc::make_mut(kept).apply(data, &mut names) {
                    break;
                }
            }
        }
        drop(names);
        // A list Discord just sent is saved for the next start.
        let sent = data["ops"]
            .as_array()
            .is_some_and(|ops| ops.iter().any(|op| op["op"] == "SYNC"));
        if changed && sent {
            cache::keep_lists(
                self.kept
                    .iter()
                    .chain(self.shown.as_ref())
                    .cloned()
                    .collect(),
            );
        }
        if changed {
            self.publish(tracker);
        }
        counted
    }

    /// Takes in a presence for the list on screen.
    pub(super) fn presence(&mut self, tracker: &Tracker, data: &Value) {
        if self
            .shown
            .as_mut()
            .is_some_and(|list| Arc::make_mut(list).presence(data))
        {
            self.publish(tracker);
        }
    }

    /// Shows the list on screen again after a change to someone it lists
    /// that came without a list operation, as GUILD_MEMBER_UPDATE's roles,
    /// nickname or timeout may.
    pub(super) fn member_changed(&self, tracker: &Tracker, data: &Value) {
        let user = data["user"]["id"].as_str();
        let listed = self.shown.as_ref().is_some_and(|list| {
            data["guild_id"] == list.guild() && user.is_some_and(|user| list.lists(user))
        });
        if listed {
            self.publish(tracker);
        }
    }

    /// Shows the list on screen again after USER_UPDATE changed this
    /// account's display name or avatar, if it lists it.
    pub(super) fn user_changed(&self, tracker: &Tracker, data: &Value) {
        let user = data["id"].as_str();
        if self
            .shown
            .as_ref()
            .is_some_and(|list| user.is_some_and(|user| list.lists(user)))
        {
            self.publish(tracker);
        }
    }

    /// Shows the group DM's members again after an event that may change
    /// them. Server events, such as presences in a server, don't.
    pub(super) fn group_event(&self, tracker: &Tracker, event: &Dispatch) {
        if self.group.is_some()
            && event.data["guild_id"].is_null()
            && matches!(
                event.event,
                Event::ReadySupplemental
                    | Event::PresenceUpdate
                    | Event::UserUpdate
                    | Event::ChannelUpdate
                    | Event::ChannelRecipientAdd
                    | Event::ChannelRecipientRemove
            )
        {
            self.publish_group(tracker);
        }
    }

    /// The members of the group DM on screen.
    pub(super) fn publish_group(&self, tracker: &Tracker) {
        let Some(channel) = &self.group else {
            return;
        };
        if let Some(mut members) = tracker.group_members(channel) {
            self.show_own(&mut members, &tracker.me);
            let _ = self.live.send(Live::Members {
                channel: channel.clone(),
                members,
            });
        }
    }

    fn publish(&self, tracker: &Tracker) {
        let Some(list) = &self.shown else {
            return;
        };
        let server = tracker
            .servers
            .iter()
            .find(|server| server.id == list.guild())
            .map(Arc::as_ref);
        let names = self
            .names
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut members = list.members(server, &names);
        self.show_own(&mut members, &tracker.me);
        let _ = self.live.send(Live::Members {
            channel: list.channel().to_owned(),
            members,
        });
    }

    /// Gives this account's row its own presence, as Discord's apps do.
    fn show_own(&self, members: &mut [ListedMember], me: &str) {
        if let Some(member) = members.iter_mut().find(|member| member.user_id == me) {
            member.presence = self.own;
            if let Some(activities) = &self.own_activities {
                member.activities = activities.clone();
                member.activity = self.own_activity.clone();
            }
        }
    }

    /// Shows the member list kept for a channel while Discord can't send it,
    /// as when starting from the saved account.
    fn show_kept(&self, snapshots: &watch::Sender<Arc<Snapshot>>, guild: &str, channel: &str) {
        let snapshot = snapshots.borrow().clone();
        let Some(server) = snapshot.servers.iter().find(|server| server.id == guild) else {
            return;
        };
        let readers = server.readers(channel);
        let Some(list) = self
            .kept
            .iter()
            .find(|list| list.guild() == guild && list.readers() == readers && list.synced())
        else {
            return;
        };
        let mut members = {
            let names = self
                .names
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            list.members(Some(server), &names)
        };
        if let Some(me) = &snapshot.user_id {
            self.show_own(&mut members, me);
        }
        let _ = self.live.send(Live::Members {
            channel: channel.to_owned(),
            members,
        });
        let online = list.online_count();
        if let Some(count) = list.count() {
            snapshots.send_modify(|snapshot| {
                let s = Arc::make_mut(snapshot);
                s.listed = Some((channel.to_owned(), count));
                s.listed_online = online.map(|n| (channel.to_owned(), n));
            });
        }
    }

    /// Keeps a member list Discord sent, for when a channel with the same
    /// readers is shown again.
    fn keep(&mut self, list: Arc<MemberList>) {
        if !list.synced() {
            return;
        }
        self.kept
            .retain(|kept| kept.guild() != list.guild() || kept.readers() != list.readers());
        self.kept.push(list);
        if self.kept.len() > LISTS {
            self.kept.remove(0);
            if self.kept.capacity() > LISTS * 2 {
                self.kept.shrink_to_fit();
            }
        }
        cache::keep_lists(self.kept.clone());
    }

    /// The member list kept for channels with these readers, shown for
    /// `channel`, or an empty one.
    fn take(&mut self, guild: &str, channel: &str, readers: &str) -> Arc<MemberList> {
        match self
            .kept
            .iter()
            .position(|list| list.guild() == guild && list.readers() == readers)
        {
            Some(index) => {
                let mut list = self.kept.remove(index);
                Arc::make_mut(&mut list).show_for(channel);
                list
            }
            None => Arc::new(MemberList::new(
                guild.to_owned(),
                channel.to_owned(),
                readers.to_owned(),
            )),
        }
    }
}

/// Computes up to three `[start, end]` row pages to subscribe for a member list,
/// mapping UI member indices back to server indices and filling middle `Row::Unknown` gaps.
fn plan_member_ranges(list: &MemberList, start: usize, end: usize) -> Option<Vec<(usize, usize)>> {
    let expected = list.expected_rows().min(member_list::MAX_ROWS);
    let first_gap = list.first_unknown(expected)?;
    if expected <= member_list::ROWS {
        return None;
    }
    let server_start = list.server_index_for_ui_row(start);
    let server_end = list.server_index_for_ui_row(end).max(server_start);
    let max_last = expected.saturating_sub(1).min(member_list::MAX_ROWS - 1);
    let lookahead_end = server_end.saturating_add(30).min(max_last);
    let check_start = server_start.min(lookahead_end);
    if list.known_range(check_start, lookahead_end) && first_gap > lookahead_end {
        return None;
    }

    const PAGE: usize = member_list::ROWS;
    let page_range = |page_start: usize| -> (usize, usize) {
        let clamped_start = page_start.min(max_last);
        (
            clamped_start,
            clamped_start
                .saturating_add(PAGE - 1)
                .min(member_list::MAX_ROWS - 1),
        )
    };

    let mut ranges = vec![page_range(0)];
    let gap_page = (first_gap / PAGE) * PAGE;
    if gap_page > 0 && gap_page <= max_last {
        ranges.push(page_range(gap_page));
    }
    let view_page = (server_start / PAGE) * PAGE;
    if view_page > 0 && view_page <= max_last {
        ranges.push(page_range(view_page));
    }
    let look_page = (lookahead_end / PAGE) * PAGE;
    if look_page > 0 && look_page <= max_last {
        ranges.push(page_range(look_page));
    }
    ranges.sort_unstable();
    ranges.dedup();
    ranges.truncate(3);
    Some(ranges)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Discord's sync of list `id` in server 10, listing Bob.
    fn sync(id: &str) -> Value {
        json!({
            "guild_id": "10", "id": id, "member_count": 1,
            "groups": [{"id": "online", "count": 1}],
            "ops": [{"op": "SYNC", "range": [0, 99], "items": [
                {"group": {"id": "online", "count": 1}},
                {"member": {"user": {"id": "2", "username": "bob"}, "roles": [], "nick": null}},
            ]}],
        })
    }

    #[tokio::test]
    async fn the_list_on_screen_is_kept_through_a_disconnect() {
        let _guard = cache::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (live, _) = broadcast::channel(8);
        let mut lists = MemberLists::new(Vec::new(), live, Arc::default(), Presence::Online);
        let mut list = MemberList::new("10".into(), "11".into(), "everyone".into());
        list.apply(&sync("everyone"), &mut Names::default());
        assert!(list.synced());
        lists.listing = Some(("10".into(), "11".into()));
        lists.shown = Some(Arc::new(list));
        lists.disconnected();
        assert!(lists.shown.is_none());
        // The next session takes it up again rather than starting empty.
        let taken = lists.take("10", "11", "everyone");
        assert!(taken.synced());
        assert_eq!(taken.count(), Some(1));
    }

    #[tokio::test]
    async fn a_channel_shown_before_keeps_its_list() {
        let _guard = cache::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (live, _) = broadcast::channel(8);
        let names = Arc::<RwLock<Names>>::default();
        let tracker = Tracker::from_ready("1".into(), &json!({}), names.clone());
        let mut lists = MemberLists::new(Vec::new(), live, names, Presence::Online);
        lists.shown = Some(Arc::new(MemberList::new(
            "10".into(),
            "11".into(),
            "everyone".into(),
        )));
        lists.update(&tracker, &sync("everyone"));
        // Another channel, with other readers, is shown: Discord stops sending
        // the first list, and its sync comes once more, late.
        let second = Arc::new(MemberList::new(
            "10".into(),
            "12".into(),
            "3007946959".into(),
        ));
        let first = lists.shown.replace(second).unwrap();
        lists.keep(first);
        lists.update(
            &tracker,
            &json!({"guild_id": "10", "id": "everyone", "ops": [{"op": "INVALIDATE", "range": [0, 99]}]}),
        );
        lists.update(&tracker, &sync("everyone"));
        assert!(
            !lists.shown.as_ref().unwrap().synced(),
            "the first channel's list isn't the second's"
        );
        // Shown again, the first channel lists Bob still.
        let names = lists.names.clone();
        let taken = lists.take("10", "11", "everyone");
        let members = taken.members(None, &names.read().unwrap());
        assert_eq!(members.len(), 1);
    }

    #[tokio::test]
    async fn this_account_shows_the_presence_it_set() {
        let (live, mut shown) = broadcast::channel(8);
        let names = Arc::<RwLock<Names>>::default();
        let tracker = Tracker::from_ready("2".into(), &json!({}), names.clone());
        let mut lists = MemberLists::new(Vec::new(), live, names, Presence::Offline);
        lists.shown = Some(Arc::new(MemberList::new(
            "10".into(),
            "11".into(),
            "everyone".into(),
        )));
        // Invisible, the account is listed online, as Discord sends it.
        let mut sync = sync("everyone");
        sync["ops"][0]["items"][1]["member"]["presence"] = json!({"status": "online"});
        lists.update(&tracker, &sync);
        let mut presence = || match shown.try_recv() {
            Ok(Live::Members { members, .. }) => members[0].presence,
            _ => panic!("no member list"),
        };
        assert_eq!(presence(), Presence::Offline);
        lists.own_presence(&tracker, &json!({"status": "idle"}));
        assert_eq!(presence(), Presence::Idle);
    }

    #[tokio::test]
    async fn new_trims_oversized_kept_lists_to_limit() {
        let (live, _) = broadcast::channel(8);
        let names = Arc::<RwLock<Names>>::default();
        let kept: Vec<MemberList> = (0..25)
            .map(|i| MemberList::new("10".into(), format!("{i}"), "everyone".into()))
            .collect();
        let lists = MemberLists::new(kept, live, names, Presence::Online);
        assert_eq!(lists.kept.len(), LISTS);
        assert_eq!(lists.kept[0].channel(), "15");
    }

    #[test]
    fn plan_member_ranges_fills_middle_holes_and_caps_above_max_rows() {
        let mut names = Names::default();
        let mut list = MemberList::new("10".into(), "11".into(), "everyone".into());
        let mk = |i: usize| json!({"member": {"user": {"id": format!("{}", 1000 + i), "username": format!("u{i}")}, "roles": [], "nick": null}});
        let page0: Vec<Value> = (0..100).map(mk).collect();
        let page2: Vec<Value> = (200..300).map(mk).collect();
        // Server has 300 rows, page 0 and page 2 arrived -> rows_len() == 300 >= expected,
        // but [100..200] is a hole of Row::Unknown that MUST still be subscribed.
        list.apply(
            &json!({
                "guild_id": "10",
                "id": "everyone",
                "member_count": 299,
                "groups": [{"id": "online", "count": 299}],
                "ops": [
                    {"op": "SYNC", "range": [0, 99], "items": page0},
                    {"op": "SYNC", "range": [200, 299], "items": page2},
                ],
            }),
            &mut names,
        );
        let ranges = plan_member_ranges(&list, 80, 110).expect("must request missing hole");
        assert!(ranges.contains(&(0, 99)));
        assert!(ranges.contains(&(100, 199)));

        // Lists larger than MAX_ROWS cap requests cleanly at MAX_ROWS - 1.
        list.apply(
            &json!({
                "guild_id": "10",
                "id": "everyone",
                "member_count": 5000,
                "groups": [{"id": "online", "count": 5000}],
                "ops": [],
            }),
            &mut names,
        );
        let capped = plan_member_ranges(&list, 2500, 2600).expect("must plan within MAX_ROWS");
        assert!(capped.iter().all(|&(_, end)| end < member_list::MAX_ROWS));
    }

    #[tokio::test]
    async fn invalidate_clears_freshness_so_returning_to_channel_resubscribes() {
        let _guard = cache::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (live, _) = broadcast::channel(8);
        let names = Arc::<RwLock<Names>>::default();
        let tracker = Tracker::from_ready("1".into(), &json!({}), names.clone());
        let mut lists = MemberLists::new(Vec::new(), live, names, Presence::Online);
        lists.shown = Some(Arc::new(MemberList::new(
            "10".into(),
            "11".into(),
            "everyone".into(),
        )));
        lists.update(&tracker, &sync("everyone"));
        assert!(lists.shown.as_ref().unwrap().heard_within(LIST_FRESH));

        // Switch to channel B, then Discord invalidates channel A's list.
        let second = Arc::new(MemberList::new(
            "10".into(),
            "12".into(),
            "3007946959".into(),
        ));
        let first = lists.shown.replace(second).unwrap();
        lists.keep(first);
        lists.update(
            &tracker,
            &json!({"guild_id": "10", "id": "everyone", "ops": [{"op": "INVALIDATE", "range": [0, 99]}]}),
        );

        // Returning to channel A must not treat the invalidated list as fresh.
        let returned = lists.take("10", "11", "everyone");
        assert!(!returned.heard_within(LIST_FRESH));
        assert!(returned.synced());
    }

    #[tokio::test]
    async fn guild_deleted_removes_viewing_and_cached_lists() {
        let _guard = cache::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (live, _) = broadcast::channel(8);
        let names = Arc::<RwLock<Names>>::default();
        let mut lists = MemberLists::new(Vec::new(), live, names, Presence::Online);
        for i in 0..10 {
            let guild = format!("g{i}");
            lists.viewing.insert(guild.clone());
            lists.keep(Arc::new(MemberList::new(
                guild,
                format!("c{i}"),
                "everyone".into(),
            )));
        }
        lists.listing = Some(("g3".into(), "c3".into()));
        lists.shown = Some(Arc::new(MemberList::new(
            "g3".into(),
            "c3".into(),
            "everyone".into(),
        )));
        lists.subscribed.insert("g3".into(), "everyone".into());
        lists.subscribed_ranges.insert("g3".into(), vec![(0, 99)]);

        lists.guild_deleted("g3");
        assert!(!lists.viewing.contains("g3"));
        assert!(!lists.subscribed.contains_key("g3"));
        assert!(!lists.subscribed_ranges.contains_key("g3"));
        assert!(lists.shown.is_none());
        assert!(lists.listing.is_none());
        assert!(lists.kept.iter().all(|l| l.guild() != "g3"));
    }
}
