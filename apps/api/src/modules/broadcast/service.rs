//! In what order a broadcast's rules apply (plan §4.1: `service` answers "in what
//! order things happen").
//!
//! # The shape of every flow here
//!
//! Validate → authorise → act → report. Validation is [`super::dto`]'s job and has
//! already happened at the handler; this layer authorises (is the caller the creator?
//! is it live?), performs the write *through* the media server, and renders.
//!
//! # Three rules that are enforced here and nowhere else
//!
//! - **Only the creator starts, ends, edits or deletes a broadcast.** A cohost may
//!   publish and moderate; they may not end the broadcast, because ending it is the
//!   creator's decision about their own channel.
//! - **A live broadcast is immutable.** A title changed under a listener is a lie they
//!   saw, and a schedule changed under a running room is meaningless.
//! - **The creator cannot join.** They are the host; joining would replace their host
//!   grant with a participant one and hand them a token that cannot administer the room
//!   they own.
//!
//! # Ordering of the media call
//!
//! The room is created *before* the row is marked live, and the token is minted *after*.
//! The reverse would leave a live broadcast whose room does not exist, and the failure
//! would appear to a listener as a silent room rather than as a 503.

use std::sync::Arc;

use meno_core::{Cursor, CursorPage, Error as MenoError};
use time::OffsetDateTime;
use uuid::Uuid;

use super::error;
use super::events::{BroadcastEvents, ParticipantChange, ParticipantFrame};
use super::media::BroadcastMedia;
use super::model::{
    Broadcast, BroadcastPatch, BroadcastStatus, EndReason, JoinOutcome, JoinRequest, LeaveOutcome,
    NewBroadcast, ParticipantRole, UserSummary, now,
};
use super::notices::BroadcastNotices;
use super::repository::{BookmarkFilter, BroadcastFilter, BroadcastRepo, ParticipantFilter};
use super::rooms::BroadcastRooms;
use super::storage::BroadcastStorage;
use crate::infrastructure::ws::model::GracePeriodConfig;
use crate::modules::broadcast::dto::{
    AddCohostRequest, BroadcastListItem, BroadcastQuery, BroadcastResponse,
    BroadcastSessionResponse, CreateBroadcastRequest, EndBroadcastResponse, LeaveBroadcastResponse,
    ParticipantListItem, ParticipantQuery, UpdateBroadcastRequest, Viewer, user_summary,
};
use crate::modules::broadcast::model::{BroadcastCohost, BroadcastParticipant};

/// Everything [`BroadcastService::new`] needs.
#[derive(Clone)]
pub struct ServiceDeps {
    /// Storage.
    pub repo: Arc<dyn BroadcastRepo>,
    /// The media server seam (§5.5).
    pub media: Arc<dyn BroadcastMedia>,
    /// The object store seam (§5.5), for cover images.
    pub storage: BroadcastStorage,
    /// Where lifecycle events go.
    ///
    /// Required, and defaulted to [`super::events::SilentEvents`] by every constructor
    /// that has no bridge: a service with "no events" *is* a service that announces
    /// nothing, so the null case is an implementation rather than an `Option` every call
    /// site has to unwrap. A client that is not told a broadcast ended still finds out on
    /// its next read (§4.6).
    pub events: Arc<dyn BroadcastEvents>,
    /// Where room membership goes when a broadcast is joined, left or ended.
    ///
    /// [`super::rooms::WsRooms`] in production, so a participant's socket is subscribed
    /// to the broadcast's room channel. Defaulted to [`super::rooms::SilentRooms`] by
    /// every constructor that has no socket layer: history still reads, it just does not
    /// arrive live (§4.6).
    pub rooms: Arc<dyn BroadcastRooms>,
    /// Where the notification rows a lifecycle owes are produced.
    ///
    /// [`super::notices::SilentNotices`] in a deployment with no inbox, and in every
    /// service test that is not about notifications: going live still works, the
    /// followers simply have nothing to read.
    pub notices: Arc<dyn BroadcastNotices>,
}

impl std::fmt::Debug for ServiceDeps {
    /// Both fields are trait objects whose `Debug` would name an adapter with a
    /// credential in it, and a `{:?}` in a log line is not worth that.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceDeps")
            .field("repo", &self.repo)
            .field("media", &self.media)
            .field("storage", &self.storage)
            .field("events", &"<dyn BroadcastEvents>")
            .field("rooms", &"<dyn BroadcastRooms>")
            .field("notices", &"<dyn BroadcastNotices>")
            .finish_non_exhaustive()
    }
}

/// The broadcast module's rules.
#[derive(Clone)]
pub struct BroadcastService {
    repo: Arc<dyn BroadcastRepo>,
    media: Arc<dyn BroadcastMedia>,
    storage: BroadcastStorage,
    events: Arc<dyn BroadcastEvents>,
    rooms: Arc<dyn BroadcastRooms>,
    notices: Arc<dyn BroadcastNotices>,
}

impl std::fmt::Debug for BroadcastService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BroadcastService")
            .field("repo", &self.repo)
            .field("media", &self.media)
            .field("storage", &self.storage)
            .field("events", &"<dyn BroadcastEvents>")
            .field("rooms", &"<dyn BroadcastRooms>")
            .field("notices", &"<dyn BroadcastNotices>")
            .finish_non_exhaustive()
    }
}

impl BroadcastService {
    /// Wire the service to its collaborators.
    #[must_use]
    pub fn new(deps: ServiceDeps) -> Self {
        Self {
            repo: deps.repo,
            media: deps.media,
            storage: deps.storage,
            events: deps.events,
            rooms: deps.rooms,
            notices: deps.notices,
        }
    }

    /// `POST /broadcasts` — create a draft or a scheduled broadcast.
    ///
    /// # Errors
    ///
    /// - [`super::error::invalid_time_zone`] when `time_zone` is not an IANA
    ///   identifier.
    /// - [`error::start_time_in_past`] when `start_time` has passed — re-checked here
    ///   even though `dto::validate` refused it, because a request validated at `t` and
    ///   handled at `t + 1s` has moved.
    /// - [`error::user_not_found`] when a cohost id has no live account.
    /// - [`error::already_live_elsewhere`] when the creator already has a broadcast on
    ///   air. Checked first, before anything is read or written: a client whose create
    ///   succeeded but whose response was lost would otherwise retry into a second
    ///   broadcast, which is exactly the shape of the bug that produced several of them.
    #[tracing::instrument(skip_all, fields(creator_id = %creator.id))]
    pub async fn create(
        &self,
        request: CreateBroadcastRequest,
        creator: UserSummary,
    ) -> Result<BroadcastResponse, MenoError> {
        if self.repo.find_live_by_creator(creator.id).await?.is_some() {
            return Err(error::already_live_elsewhere());
        }

        // One open schedule per account at a time. Checked here rather than in the
        // client: the dialog that picks the time is only one of the ways a row can be
        // scheduled, and a client-side rule would still let a retry through. The slot is
        // freed by cancelling the schedule or by ending the broadcast after going live —
        // not by its start time passing.
        if request.start_time.is_some()
            && self
                .repo
                .find_open_scheduled_by_creator(creator.id, None)
                .await?
                .is_some()
        {
            return Err(error::already_scheduled());
        }

        if let Some(zone) = request.time_zone.as_deref() {
            check_time_zone(zone)?;
        }
        if request.start_time.is_some_and(|start| start <= now()) {
            return Err(error::start_time_in_past());
        }

        let cohosts = self.resolve_cohosts(&creator.id, request.cohosts).await?;

        let row = self
            .repo
            .create(NewBroadcast {
                creator_id: creator.id,
                title: request.title,
                description: request.description,
                time_zone: request.time_zone,
                image_id: request.image_id,
                image_url: request.image_url,
                start_time: request.start_time,
                recording_enabled: request.recording_enabled.unwrap_or(false),
                cohosts,
            })
            .await?;

        // A new draft does not move the home sections; only a broadcast that went
        // live, changed, was deleted or ended does. `go_live` is where the home gets
        // nudged for a newly live broadcast.
        self.render(row, Some(creator), None).await
    }

    /// `GET /broadcasts/{id}` — one broadcast, with the caller's view of it.
    ///
    /// # Errors
    ///
    /// [`error::not_found`] when no live broadcast carries that id, including one that
    /// was soft-deleted — a deleted broadcast and a broadcast that never existed answer
    /// identically so the endpoint cannot be used to discover deleted ids.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id))]
    pub async fn get(
        &self,
        id: Uuid,
        viewer: Option<&UserSummary>,
    ) -> Result<BroadcastResponse, MenoError> {
        let row = self.require(id).await?;
        let viewer = match viewer {
            Some(viewer) => Some(self.viewer_for(&row, viewer).await?),
            None => None,
        };

        self.render(row, None, viewer).await
    }

    /// `GET /broadcasts` — a keyset-paginated feed.
    ///
    /// # Errors
    ///
    /// [`MenoError::BadRequest`] with [`meno_core::ErrorCode::InvalidCursor`] when the
    /// `?cursor=` cannot be decoded. The decoding happens here rather than in a handler
    /// so the SQL below cannot be built from an opaque string by any other caller.
    #[tracing::instrument(skip_all)]
    pub async fn list(
        &self,
        query: &BroadcastQuery,
    ) -> Result<CursorPage<BroadcastListItem>, MenoError> {
        let cursor = decode_cursor(query.cursor())?;
        let rows = self
            .repo
            .list(BroadcastFilter {
                creator_id: query.creator_id,
                status: query.status,
                q: query.keywords().map(str::to_owned),
                limit_plus_one: query.limit_plus_one(),
                cursor,
                order: query.effective_order(),
            })
            .await?;

        let items = self.project_items(&rows.iter().collect::<Vec<_>>()).await?;

        Ok(CursorPage::from_rows(items, query.limit(), |item| {
            Cursor::from_timestamp_id(item.created_at, item.id)
        }))
    }

    /// `GET /broadcasts/bookmarks` — the caller's kept broadcasts.
    ///
    /// Ordered by when the account saved each one, not by when the broadcast was
    /// created: this is a list of decisions the account made, and the newest
    /// decision is the one somebody is looking for.
    ///
    /// # Errors
    ///
    /// [`MenoError::BadRequest`] with [`meno_core::ErrorCode::InvalidCursor`] when
    /// `?cursor=` cannot be decoded — the same edge check every list makes, so no
    /// `WHERE` clause is ever built from a string.
    #[tracing::instrument(skip_all, fields(user_id = %viewer.id))]
    pub async fn bookmarks(
        &self,
        query: &BroadcastQuery,
        viewer: &UserSummary,
    ) -> Result<CursorPage<BroadcastListItem>, MenoError> {
        let limit = query.limit();
        let mut rows = self
            .repo
            .list_bookmarks(BookmarkFilter {
                user_id: viewer.id,
                limit_plus_one: query.limit_plus_one(),
                cursor: decode_cursor(query.cursor())?,
            })
            .await?;

        let has_next_page = rows.len() > limit as usize;
        if has_next_page {
            rows.truncate(limit as usize);
        }

        // The cursor walks `(saved_at, broadcast_id)` — the index migration 0007
        // created — and is only emitted when there is a page after this one.
        let next_cursor = if has_next_page {
            rows.last()
                .map(|row| Cursor::from_timestamp_id(row.saved_at, row.broadcast.id))
        } else {
            None
        };

        let mut data = self
            .project_items(&rows.iter().map(|row| &row.broadcast).collect::<Vec<_>>())
            .await?;
        for (item, row) in data.iter_mut().zip(&rows) {
            item.saved_at = Some(row.saved_at);
        }

        Ok(CursorPage {
            data,
            next_cursor,
            has_next_page,
        })
    }

    /// `POST /broadcasts/{id}/bookmark` — keep a broadcast for later.
    ///
    /// Idempotent: keeping one that is already kept answers with the same record
    /// rather than a conflict, because a star pressed twice is not a client bug.
    ///
    /// # Errors
    ///
    /// [`error::not_found`] when no live broadcast carries that id.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn bookmark(
        &self,
        id: Uuid,
        actor: &UserSummary,
    ) -> Result<BroadcastResponse, MenoError> {
        let row = self.require(id).await?;
        self.repo.add_bookmark(actor.id, id).await?;

        // Rendered after the write, so `isBookmarked` is read back from the
        // table rather than asserted from what this flow thinks it did.
        let viewer = self.viewer_for(&row, actor).await?;
        self.render(row, None, Some(viewer)).await
    }

    /// `DELETE /broadcasts/{id}/bookmark` — forget one.
    ///
    /// Removing a bookmark that is not there is a success: the caller asked for
    /// it to be gone and it is.
    ///
    /// # Errors
    ///
    /// [`error::not_found`] when no live broadcast carries that id.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn remove_bookmark(&self, id: Uuid, actor: &UserSummary) -> Result<(), MenoError> {
        self.require(id).await?;
        self.repo.remove_bookmark(actor.id, id).await?;
        Ok(())
    }

    /// `PATCH /broadcasts/{id}` — edit, as the creator.
    ///
    /// # Errors
    ///
    /// [`error::not_creator`], [`error::broadcast_is_live`] when it is live,
    /// [`error::invalid_time_zone`], [`error::start_time_in_past`], or
    /// [`error::cohost_limit_reached`] — the limit is a service rule because the
    /// database has no constraint for it.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn update(
        &self,
        id: Uuid,
        request: UpdateBroadcastRequest,
        actor: &UserSummary,
    ) -> Result<BroadcastResponse, MenoError> {
        let existing = self.require(id).await?;
        require_creator(&existing, actor)?;
        if existing.is_live() {
            return Err(error::broadcast_is_live());
        }

        // Rescheduling is held to the same one-at-a-time rule as creating, with this
        // row excluded so an edit that keeps its own time is not a collision.
        if request.start_time.is_some()
            && self
                .repo
                .find_open_scheduled_by_creator(actor.id, Some(id))
                .await?
                .is_some()
        {
            return Err(error::already_scheduled());
        }

        if let Some(zone) = request.time_zone.as_deref() {
            check_time_zone(zone)?;
        }
        if request.start_time.is_some_and(|start| start <= now()) {
            return Err(error::start_time_in_past());
        }

        let cohosts = match &request.cohosts {
            Some(list) => Some(self.resolve_cohosts(&actor.id, Some(list.clone())).await?),
            None => None,
        };

        let row = self
            .repo
            .update(
                id,
                BroadcastPatch {
                    title: request.title,
                    description: request.description,
                    time_zone: request.time_zone,
                    image_id: request.image_id,
                    image_url: request.image_url,
                    start_time: request.start_time,
                    recording_enabled: request.recording_enabled,
                    cohosts,
                },
            )
            .await?;

        let creator = self.creator_of(&row).await?;
        let viewer = self.viewer_for(&row, actor).await?;
        let response = self.render(row, Some(creator), Some(viewer)).await?;

        // A title, a cover or a schedule time is drawn on a home card, so an edit
        // that landed invalidates it. Announced after the write: a client that
        // refetches on the frame must find the new values.
        self.notify_home().await;

        Ok(response)
    }

    /// `POST /broadcasts/{id}/image` — replace the cover, as the creator (§3.3).
    ///
    /// One call rather than a pre-signed PUT plus a PATCH: the client sends the bytes and
    /// the API decides the key, so the row can never be made to point at an object that
    /// was never written, and a failed write can be undone before anything references it.
    /// That is what lets the create and edit flows collect a title, a description and a
    /// picture as one action (§3.3 retired pre-signing for exactly this).
    ///
    /// # Ordering, and why this order
    ///
    /// Authorise (creator, not live) → store → write the row → delete the *previous*
    /// object. Storing before the row write means a store failure leaves the row
    /// untouched; writing the row before the delete means the worst case is an orphaned
    /// blob rather than a cover that does not load. A failed row write deletes the object
    /// it just stored, so a retry starts from a clean slate instead of leaking one object
    /// per attempt.
    ///
    /// # Errors
    ///
    /// [`error::not_creator`], [`error::broadcast_is_live`], the image rules in
    /// [`super::storage`] (422 with field `file`), or [`error::storage_unavailable`]
    /// (503).
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn set_image(
        &self,
        id: Uuid,
        bytes: &[u8],
        actor: &UserSummary,
    ) -> Result<BroadcastResponse, MenoError> {
        let existing = self.require(id).await?;
        require_creator(&existing, actor)?;
        if existing.is_live() {
            return Err(error::broadcast_is_live());
        }

        let previous = existing.image_id.clone();
        let stored = self.storage.put_image(id, bytes).await?;

        let row = match self
            .repo
            .update(
                id,
                BroadcastPatch {
                    title: None,
                    description: None,
                    time_zone: None,
                    image_id: Some(stored.key.clone()),
                    image_url: stored.url.clone(),
                    start_time: None,
                    recording_enabled: None,
                    cohosts: None,
                },
            )
            .await
        {
            Ok(row) => row,
            Err(failure) => {
                // Nothing references the new object yet, so leaving it would be a leak
                // with no row to find it by.
                if let Err(error) = self.storage.delete_image(&stored.key).await {
                    tracing::warn!(
                        %error,
                        key = %stored.key,
                        "could not undo a cover upload after a failed write"
                    );
                }
                return Err(failure);
            }
        };

        // Only a *different* previous key is worth deleting: the same key was overwritten
        // by the upload above, and deleting it would remove the cover we just stored.
        if let Some(previous) = previous.filter(|previous| previous != &stored.key)
            && let Err(error) = self.storage.delete_image(&previous).await
        {
            tracing::warn!(%error, key = %previous, "replaced cover image could not be deleted");
        }

        let creator = self.creator_of(&row).await?;
        let viewer = self.viewer_for(&row, actor).await?;
        let response = self.render(row, Some(creator), Some(viewer)).await?;

        // The new cover is what a home card draws.
        self.notify_home().await;

        Ok(response)
    }

    /// `DELETE /broadcasts/{id}` — soft-delete, as the creator.
    ///
    /// # Errors
    ///
    /// [`error::not_creator`], or [`error::broadcast_is_live`] — deleting a live
    /// broadcast would strand every participant in a room nobody owns.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn delete(&self, id: Uuid, actor: &UserSummary) -> Result<(), MenoError> {
        let existing = self.require(id).await?;
        require_creator(&existing, actor)?;
        if existing.is_live() {
            return Err(error::broadcast_is_live());
        }

        self.repo.soft_delete(id).await?;

        // Any open page for it is now a page for nothing: a client that followed a
        // shared link has no other way to learn the broadcast is gone.
        self.events.broadcast_deleted(id).await;

        // The deleted broadcast disappears from every home section it was in.
        self.notify_home().await;

        Ok(())
    }

    /// `POST /broadcasts/{id}/live` — go live, as the creator.
    ///
    /// # Errors
    ///
    /// [`error::not_creator`], [`error::already_live`],
    /// [`error::already_live_elsewhere`] when the creator has a *different* broadcast on
    /// air, [`error::media_unavailable`] when the room cannot be created, or
    /// [`error::internal`].
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn go_live(
        &self,
        id: Uuid,
        actor: &UserSummary,
    ) -> Result<BroadcastSessionResponse, MenoError> {
        let existing = self.require(id).await?;
        require_creator(&existing, actor)?;

        // A broadcast is one event. Re-opening an ended row wrote `active` over it while
        // its `end_time` stayed, which made it live to the catalogue and dead to `end`,
        // `resume` and the reaper — and it held this creator's one on-air slot forever.
        if existing.end_time.is_some() || existing.status == BroadcastStatus::Ended {
            return Err(error::broadcast_already_ended());
        }
        if existing.is_live() {
            return Err(error::already_live());
        }

        // The other half of the one-on-air rule: this row is a draft, but another of
        // the creator's rows may be live. The unique index refuses the write anyway;
        // checking here is what makes the answer a named 409 instead of an unexplained
        // `already_live` from `mark_live`'s `None`.
        if self.repo.find_live_by_creator(actor.id).await?.is_some() {
            return Err(error::already_live_elsewhere());
        }

        // Room first: a row marked live with no room behind it is a broadcast that
        // looks live to every client and is not.
        self.media.create_room(id).await?;

        // The token before the commit. Minting it after `mark_live` left the row live
        // behind every signing failure, and the retry then read `already_live` for a
        // broadcast no client had ever entered.
        let token = self
            .media
            .mint_join_token(actor, id, ParticipantRole::Host)
            .await?;

        if self.repo.mark_live(id, now()).await?.is_none() {
            // Something won the race: a second go-live, an end between the read and the
            // write, or a terminal row. Re-read so the answer says which it was instead
            // of blaming "already live" for every case.
            let current = self.require(id).await?;
            return Err(if current.end_time.is_some() {
                error::broadcast_already_ended()
            } else {
                error::already_live()
            });
        }

        // The host's participant row is written by the same join path a listener uses,
        // so "who is in this room" has one answer rather than two.
        self.repo
            .join(JoinRequest {
                broadcast_id: id,
                participant_id: actor.id,
                role: ParticipantRole::Host,
            })
            .await?;

        // The host is a room member from the moment the broadcast is on air, not from
        // their first chat frame: without this the room's fan-out — including the
        // messages other participants send — reaches nobody, because delivery walks the
        // membership this call records.
        self.rooms.joined(actor.id, id).await;

        let row = self.require(id).await?;
        let creator = self.creator_of(&row).await?;
        let viewer = self.viewer_for(&row, actor).await?;

        let response = BroadcastSessionResponse {
            broadcast: self.assemble(&row, Some(creator), Some(viewer)).await?,
            token,
        };

        // Announced from the response the creator is about to receive, so the frame a
        // subscriber gets is byte-for-byte the shape `GET /broadcasts/{id}` answers
        // with — one type, one spelling, no second read to build it.
        self.events
            .broadcast_created(&response.broadcast, &[actor.id])
            .await;

        // The inbox half of the same fact: a follower who was not watching the home
        // screen still hears that the creator is live. Best-effort by contract, so a
        // notification outage cannot fail a broadcast that is already on air.
        self.notices.started(&response.broadcast).await;
        // Everybody else's "now live" section changed, and only this global nudge can
        // tell them: the follow graph this module would fan a `newBroadcast` out over
        // does not exist here.
        self.notify_home().await;

        Ok(response)
    }

    /// `POST /broadcasts/{id}/end` — end it, as the creator.
    ///
    /// # Errors
    ///
    /// [`error::not_creator`] or [`error::not_live`]. A media failure while tearing the
    /// room down is logged and swallowed: the broadcast is already ended in the
    /// database, and refusing the response would tell the client it is still live.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn end(
        &self,
        id: Uuid,
        actor: &UserSummary,
    ) -> Result<EndBroadcastResponse, MenoError> {
        let existing = self.require(id).await?;
        require_creator(&existing, actor)?;

        // Already over: End is idempotent, so a client whose response was lost — or whose
        // body failed to parse — can say it twice and be told the same thing. The old
        // 409 here is what made a successfully ended broadcast look unended to a caller
        // that retried, and what made a stuck `active` + `end_time` row impossible to
        // close at all.
        if existing.end_time.is_some() || existing.status == BroadcastStatus::Ended {
            return Ok(ended_summary(
                &existing,
                existing.end_time.unwrap_or_else(now),
            ));
        }

        if !existing.is_live() {
            return Err(error::not_live());
        }

        let ended_at = now();

        // Who has to hear it, computed *before* the room is torn down and the roster
        // closed: both of those erase the answer. One helper for every room-wide
        // announcement, so a participant who is on this application's roster but not on
        // the media server's cannot be missed by one path and reached by another.
        let recipients = self.room_recipients(&existing).await;

        let row = self
            .repo
            .mark_ended(id, EndReason::Normal, ended_at)
            .await?
            .ok_or_else(error::not_live)?;

        if let Err(failure) = self.media.end_room(id).await {
            tracing::warn!(%failure, broadcast_id = %id, "room teardown failed after end");
        }

        // Every open row is closed with the broadcast. Best effort: the row is already
        // ended, and failing the response would tell the client the opposite of what
        // happened — but a stale roster is a live count that never falls and a next
        // broadcast whose all-time counter starts from a room that never emptied.
        match self.repo.close_participants(id, ended_at).await {
            Ok(closed) => tracing::info!(broadcast_id = %id, closed, "closed participant rows"),
            Err(failure) => {
                tracing::error!(%failure, broadcast_id = %id, "could not close participant rows");
            }
        }

        // The room is over, so every replica that was subscribed drops its membership
        // and its channel. Doing this here rather than leaving it to each socket's
        // disconnect is what stops a participant who keeps the app open from receiving
        // frames for a broadcast that ended.
        self.rooms.closed(id).await;

        // The same announcement the reaper makes for an abandoned broadcast. Without it
        // a participant on the room page is only told what happened by the host's own
        // client, and a host whose device died mid-request would leave them in a room
        // that no longer exists.
        self.events
            .ended(row.id, EndReason::Normal, &recipients)
            .await;

        // The inbox row the same recipients are owed. `recipients` was computed before
        // the roster closed, which is what makes it the audience rather than a guess.
        self.notices.ended(row.id, &row.title, &recipients).await;

        // And the ended broadcast leaves the home sections it was drawn in.
        self.notify_home().await;

        Ok(ended_summary(&row, ended_at))
    }

    /// `POST /broadcasts/{id}/resume` — re-enter a live broadcast this account is
    /// already part of.
    ///
    /// A restart needs this and cannot use the other two: `go_live` refuses a broadcast
    /// that is already on air, and `join` refuses the creator. Both refusals are right
    /// on their own — neither is a "come back" — so coming back has its own flow.
    ///
    /// It exists because a media token lives for minutes, not hours: the token in a
    /// session stored before the process died is expired by the time the app is back, so
    /// re-entering means asking the API for a fresh one. Nothing about the broadcast
    /// changes; this is the same host, the same room, and the same roster row re-opened.
    ///
    /// # Errors
    ///
    /// [`error::not_live`] when it is not on air, [`error::not_joined`] when the caller
    /// is neither its host, one of its cohosts, nor on its roster,
    /// [`error::media_unavailable`] when a fresh token cannot be minted.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn resume(
        &self,
        id: Uuid,
        actor: &UserSummary,
    ) -> Result<BroadcastSessionResponse, MenoError> {
        let existing = self.require(id).await?;
        if !existing.is_live() {
            return Err(error::not_live());
        }

        let role = self.role_for(&existing, actor.id).await?;
        if role == ParticipantRole::Participant
            && self.repo.find_participant(id, actor.id).await?.is_none()
        {
            // Not on the roster and not invited: this is a join, and a join of a live
            // broadcast is a deliberate act rather than something a launch does.
            return Err(error::not_joined());
        }

        // The room may have been torn down while nobody was in it — a broadcast two
        // minutes from being reaped is exactly the one a host comes back to — and
        // creating it is idempotent.
        if role == ParticipantRole::Host {
            self.media.create_room(id).await?;
        }

        // Re-opening a closed roster row, or doing nothing when it is still open: both
        // are what "this client is here" means, and the all-time counter moves for the
        // first only.
        self.repo
            .join(JoinRequest {
                broadcast_id: id,
                participant_id: actor.id,
                role,
            })
            .await?;

        let token = self.media.mint_join_token(actor, id, role).await?;

        // Coming back is a re-subscribe: the socket that reconnects is a new connection
        // on this replica, and the room membership recorded for the old one went with
        // it. Idempotent on both the local registry and the shared SET.
        self.rooms.joined(actor.id, id).await;

        let row = self.require(id).await?;
        let creator = self.creator_of(&row).await?;
        let viewer = self.viewer_for(&row, actor).await?;

        Ok(BroadcastSessionResponse {
            broadcast: self.assemble(&row, Some(creator), Some(viewer)).await?,
            token,
        })
    }

    /// `POST /broadcasts/{id}/token` — a fresh media token for a session already in a
    /// live broadcast.
    ///
    /// The role is read from the broadcast, never from the request: a cohost demoted
    /// since they joined gets a participant token, and somebody removed from the roster
    /// is refused. Nothing here re-joins them or changes the roster — a refresh is not a
    /// re-entry, and announcing one again would duplicate the room's presence event.
    ///
    /// # Errors
    ///
    /// [`error::not_live`] when it is not on air, [`error::not_joined`] when the caller is
    /// neither its host, a current cohost, nor on its open roster,
    /// [`error::media_unavailable`] when a token cannot be minted.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn token(
        &self,
        id: Uuid,
        actor: &UserSummary,
    ) -> Result<BroadcastSessionResponse, MenoError> {
        let existing = self.require(id).await?;
        if !existing.is_live() {
            return Err(error::not_live());
        }

        let role = self.role_for(&existing, actor.id).await?;
        if role == ParticipantRole::Participant {
            let present = self
                .repo
                .find_participant(id, actor.id)
                .await?
                .is_some_and(|participant| participant.is_present());
            if !present {
                return Err(error::not_joined());
            }
        }

        let token = self.media.mint_join_token(actor, id, role).await?;
        let row = self.require(id).await?;
        let creator = self.creator_of(&row).await?;
        let viewer = self.viewer_for(&row, actor).await?;

        Ok(BroadcastSessionResponse {
            broadcast: self.assemble(&row, Some(creator), Some(viewer)).await?,
            token,
        })
    }

    /// `POST /broadcasts/{id}/join` — join a live broadcast.
    ///
    /// # Errors
    ///
    /// [`error::not_live`], [`error::creator_cannot_join`], [`error::already_joined`],
    /// or [`error::media_unavailable`].
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, user = %user.id))]
    pub async fn join(
        &self,
        id: Uuid,
        user: &UserSummary,
    ) -> Result<BroadcastSessionResponse, MenoError> {
        let row = self.require(id).await?;
        if !row.is_live() {
            return Err(error::not_live());
        }
        if row.creator_id == user.id {
            return Err(error::creator_cannot_join());
        }

        // One read answers both questions this flow asks: what the account may do, and
        // who has to hear that they arrived.
        let cohosts = self.repo.list_cohosts(id).await?;
        let role = role_in(&row, &cohosts, user.id);

        match self
            .repo
            .join(JoinRequest {
                broadcast_id: id,
                participant_id: user.id,
                role,
            })
            .await?
        {
            JoinOutcome::Joined | JoinOutcome::Rejoined => {}
            JoinOutcome::AlreadyPresent => return Err(error::already_joined()),
        }
        let token = self.media.mint_join_token(user, id, role).await?;

        // After the token, not before: a join whose media token could not be minted is
        // a client that never enters the room, and subscribing it would leave a member
        // nobody can deliver anything useful to.
        self.rooms.joined(user.id, id).await;

        let row = self.require(id).await?;
        let creator = self.creator_of(&row).await?;
        let viewer = self.viewer_for(&row, user).await?;

        let response = BroadcastSessionResponse {
            broadcast: self.assemble(&row, Some(creator), Some(viewer)).await?,
            token,
        };

        // Announced once the token exists: a frame about a participant who was never
        // given a room to enter would be an announcement about nobody. The count comes
        // from the response the joiner receives, so the number a host applies is the
        // number the joiner was shown.
        self.announce_roster_change(
            &row,
            &cohosts,
            participant_frame(user, role, true),
            response.broadcast.live_participants_count,
            user.id,
        )
        .await;

        Ok(response)
    }

    /// `POST /broadcasts/{id}/leave`.
    ///
    /// # Errors
    ///
    /// [`error::not_joined`] or [`error::host_cannot_leave`].
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, user = %user.id))]
    pub async fn leave(
        &self,
        id: Uuid,
        user: &UserSummary,
    ) -> Result<LeaveBroadcastResponse, MenoError> {
        let row = self.require(id).await?;
        let cohosts = self.repo.list_cohosts(id).await?;
        let role = role_in(&row, &cohosts, user.id);

        match self.repo.leave(id, user.id).await? {
            LeaveOutcome::IsHost => return Err(error::host_cannot_leave()),
            LeaveOutcome::NotPresent => return Err(error::not_joined()),
            LeaveOutcome::Left => {}
        }

        // Best effort, and deliberately not fatal: the row is closed either way, and a
        // de-participant still in the room is a media problem rather than a lost write.
        if let Err(failure) = self.media.remove_participant(id, user.id).await {
            tracing::warn!(%failure, broadcast_id = %id, "evicting a departed participant failed");
        }

        // And out of the delivery room: the row is closed, so this socket must stop
        // receiving frames for a room the account is no longer in.
        self.rooms.left(user.id, id).await;

        // The count after the leave, because that is what the room header draws next.
        // A read that fails must not fail the leave: the row is already closed, and the
        // client that cares will refetch.
        let count = self.repo.live_participant_count(id).await.unwrap_or(0);
        self.announce_roster_change(
            &row,
            &cohosts,
            participant_frame(user, role, false),
            count,
            user.id,
        )
        .await;

        // A participant leaving does not change what any home section draws, so no
        // home nudge here.
        Ok(LeaveBroadcastResponse {
            success: true,
            broadcast_id: id,
            user_id: user.id,
            left_at: now(),
        })
    }

    /// `POST /broadcasts/{id}/cohosts` — invite one, as the creator.
    ///
    /// §8.6 makes co-hosting a two-step handshake: this writes the invitation and tells
    /// the invitee, but the cohost list changes only when they accept. The notification
    /// row is created here, with the invitation, so the invitee's inbox and socket
    /// arrive together.
    ///
    /// # Errors
    ///
    /// [`error::not_creator`], [`error::cannot_add_self_as_cohost`],
    /// [`error::user_not_found`], [`error::already_cohost`] or
    /// [`error::cohost_limit_reached`].
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn add_cohost(
        &self,
        id: Uuid,
        request: AddCohostRequest,
        actor: &UserSummary,
    ) -> Result<super::dto::CohostInvitationResponse, MenoError> {
        let row = self.require(id).await?;
        require_creator(&row, actor)?;

        if request.cohost == actor.id {
            return Err(error::cannot_add_self_as_cohost());
        }

        let existing = self.repo.list_cohosts(id).await?;
        if existing.iter().any(|c| c.cohost_id == request.cohost) {
            return Err(error::already_cohost());
        }
        if existing.len() >= super::dto::MAX_COHOSTS {
            return Err(error::cohost_limit_reached(super::dto::MAX_COHOSTS));
        }

        let user = self
            .repo
            .find_user(request.cohost)
            .await?
            .ok_or_else(error::user_not_found)?;

        // Re-issuing an outstanding invitation is deliberate: the upsert refreshes it,
        // and the invitee gets one more frame rather than a silent no-op.
        let invitation = self
            .repo
            .create_invitation(id, actor.id, request.cohost)
            .await?;
        let invitee = user_summary(user.id, user.full_name, user.avatar_id, user.avatar_url);

        self.events
            .cohost_invited(
                id,
                invitation.id,
                &actor.full_name,
                &row.title,
                &[request.cohost],
            )
            .await;
        self.notices
            .cohost_invited(id, &row.title, actor, request.cohost)
            .await;

        Ok(super::dto::CohostInvitationResponse {
            id: invitation.id,
            broadcast_id: id,
            invitee,
            status: invitation.status.as_str().to_owned(),
            created_at: invitation.created_at,
        })
    }

    /// `GET /broadcasts/co-host-invitations` — the invitations this account can answer.
    ///
    /// Scoped to the caller: an account can read only the invitations addressed to it,
    /// which is why the method takes no id. An invitation to a broadcast that has ended
    /// or been deleted is omitted by the repository — there is nothing left to co-host.
    ///
    /// # Errors
    ///
    /// A repository failure.
    #[tracing::instrument(skip_all, fields(actor = %actor.id))]
    pub async fn pending_cohost_invitations(
        &self,
        actor: &UserSummary,
    ) -> Result<Vec<super::dto::PendingCohostInvitationResponse>, MenoError> {
        let rows = self.repo.list_pending_invitations(actor.id).await?;
        Ok(rows
            .into_iter()
            .map(|row| super::dto::PendingCohostInvitationResponse {
                id: row.id,
                broadcast_id: row.broadcast_id,
                broadcast_title: row.broadcast_title,
                inviter_name: row.inviter_name,
                status: row.status.as_str().to_owned(),
                created_at: row.created_at,
            })
            .collect())
    }

    /// `POST /broadcasts/{id}/cohosts/{invitationId}/accept` — the invitee's yes.
    ///
    /// Accepting into a live room also mints the cohost's publish token and sends it on
    /// `newCohost`; a draft has no room yet, so the token is minted on go-live instead.
    ///
    /// # Errors
    ///
    /// [`error::not_found`] when the invitation is not this invitee's on this broadcast,
    /// 409 when it is no longer pending.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, invitation_id = %invitation_id, actor = %actor.id))]
    pub async fn accept_cohost_invitation(
        &self,
        id: Uuid,
        invitation_id: Uuid,
        actor: &UserSummary,
    ) -> Result<super::dto::CohostSessionResponse, MenoError> {
        let row = self.require(id).await?;
        let invitation = self
            .repo
            .find_invitation(invitation_id)
            .await?
            .ok_or_else(error::not_found)?;

        if invitation.broadcast_id != id || invitation.invitee_id != actor.id {
            return Err(error::not_found());
        }
        if invitation.status != super::model::InvitationStatus::Pending {
            return Err(MenoError::Conflict {
                code: meno_core::ErrorCode::Conflict,
                message: "this cohost invitation is no longer pending".to_owned(),
            });
        }

        let existing = self.repo.list_cohosts(id).await?;
        if !existing.iter().any(|c| c.cohost_id == actor.id) {
            if existing.len() >= super::dto::MAX_COHOSTS {
                return Err(error::cohost_limit_reached(super::dto::MAX_COHOSTS));
            }
            let mut ids: Vec<Uuid> = existing.iter().map(|c| c.cohost_id).collect();
            ids.push(actor.id);
            self.repo.set_cohosts(id, row.creator_id, &ids).await?;
        }

        self.repo
            .respond_invitation(
                invitation_id,
                super::model::InvitationStatus::Accepted,
                now(),
            )
            .await?;

        let token = if row.is_live() {
            let token = self
                .media
                .mint_join_token(actor, id, ParticipantRole::Cohost)
                .await?;
            self.repo
                .join(JoinRequest {
                    broadcast_id: id,
                    participant_id: actor.id,
                    role: ParticipantRole::Cohost,
                })
                .await?;
            // The socket has to be in the room before the token is used to publish to
            // it, exactly as `join` does for a listener.
            self.rooms.joined(actor.id, id).await;
            self.events
                .cohost_joined(id, actor.id, &actor.full_name, &token, &[actor.id])
                .await;
            Some(token)
        } else {
            None
        };

        self.events
            .cohost_accepted(id, actor.id, &actor.full_name, &[row.creator_id])
            .await;

        Ok(super::dto::CohostSessionResponse {
            user: user_summary(
                actor.id,
                actor.full_name.clone(),
                actor.avatar_id.clone(),
                actor.avatar_url.clone(),
            ),
            livekit_token: token,
        })
    }

    /// `POST /broadcasts/{id}/cohosts/{invitationId}/decline` — the invitee's no.
    ///
    /// # Errors
    ///
    /// [`error::not_found`] when the invitation is not this invitee's, 409 when it is no
    /// longer pending.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, invitation_id = %invitation_id, actor = %actor.id))]
    pub async fn decline_cohost_invitation(
        &self,
        id: Uuid,
        invitation_id: Uuid,
        actor: &UserSummary,
    ) -> Result<(), MenoError> {
        let row = self.require(id).await?;
        let invitation = self
            .repo
            .find_invitation(invitation_id)
            .await?
            .ok_or_else(error::not_found)?;

        if invitation.broadcast_id != id || invitation.invitee_id != actor.id {
            return Err(error::not_found());
        }
        if invitation.status != super::model::InvitationStatus::Pending {
            return Err(MenoError::Conflict {
                code: meno_core::ErrorCode::Conflict,
                message: "this cohost invitation is no longer pending".to_owned(),
            });
        }

        self.repo
            .respond_invitation(
                invitation_id,
                super::model::InvitationStatus::Declined,
                now(),
            )
            .await?;
        self.events
            .cohost_declined(id, actor.id, &[row.creator_id])
            .await;

        Ok(())
    }

    /// The §8.2 start job: a broadcast whose start time has arrived gets one reminder to
    /// the creator's subscribers.
    ///
    /// It deliberately does **not** go live. The module guide is explicit that the
    /// creator still presses go-live; the job only makes the scheduled moment visible.
    /// `scheduled_notified_at` is claimed before anything is sent, so a restart cannot
    /// repeat the reminder.
    ///
    /// # Errors
    ///
    /// A repository failure, before or during the sweep.
    #[tracing::instrument(skip_all)]
    pub async fn announce_due_scheduled(&self, at: OffsetDateTime) -> Result<usize, MenoError> {
        let due = self.repo.list_due_scheduled(at).await?;
        let mut sent = 0;

        for row in due {
            if !self.repo.mark_scheduled_notified(row.id, at).await? {
                continue;
            }

            let response = self.render(row, None, None).await?;
            let recipients = self.notices.scheduled(&response).await;
            self.events
                .scheduled_broadcast(&response, &recipients)
                .await;
            sent += 1;
        }

        Ok(sent)
    }

    /// `DELETE /broadcasts/{id}/cohosts/{cohostId}` — remove one, as the creator.
    ///
    /// # Errors
    ///
    /// [`error::not_creator`] or [`error::not_joined`] when there is no such cohost —
    /// which is the honest answer for "that user is not a cohost of this broadcast".
    #[tracing::instrument(skip_all, fields(broadcast_id = %id, actor = %actor.id))]
    pub async fn remove_cohost(
        &self,
        id: Uuid,
        cohost_id: Uuid,
        actor: &UserSummary,
        remove_from_room: bool,
    ) -> Result<(), MenoError> {
        let row = self.require(id).await?;
        require_creator(&row, actor)?;

        let existing = self.repo.list_cohosts(id).await?;
        if !existing.iter().any(|cohost| cohost.cohost_id == cohost_id) {
            return Err(error::not_joined());
        }

        let ids: Vec<Uuid> = existing
            .iter()
            .map(|c| c.cohost_id)
            .filter(|id| *id != cohost_id)
            .collect();
        self.repo.set_cohosts(id, actor.id, &ids).await?;

        // The demoted account is still in the room and still holds a cohost token; tell
        // it, with a listener token, before (or instead of) evicting it.
        if row.is_live() && !remove_from_room {
            match self.repo.find_user(cohost_id).await {
                Ok(Some(user)) => {
                    let who =
                        user_summary(user.id, user.full_name, user.avatar_id, user.avatar_url);
                    match self
                        .media
                        .mint_join_token(&who, id, ParticipantRole::Participant)
                        .await
                    {
                        Ok(token) => {
                            self.events.cohost_demoted(id, &token, &[cohost_id]).await;
                        }
                        Err(failure) => tracing::warn!(
                            %failure,
                            broadcast_id = %id,
                            cohost_id = %cohost_id,
                            "minting a listener token for a removed cohost failed"
                        ),
                    }
                }
                Ok(None) => {}
                Err(failure) => tracing::warn!(
                    %failure,
                    broadcast_id = %id,
                    cohost_id = %cohost_id,
                    "reading a removed cohost failed"
                ),
            }
        }

        // Demoted to a listener in the room, and evicted if the caller asked: a
        // de-cohosted participant who keeps publishing is the failure
        // `remove_from_room` exists to prevent, and its default is the safe branch.
        self.repo
            .join(JoinRequest {
                broadcast_id: id,
                participant_id: cohost_id,
                role: ParticipantRole::Participant,
            })
            .await?;

        if remove_from_room && let Err(failure) = self.media.remove_participant(id, cohost_id).await
        {
            tracing::warn!(%failure, broadcast_id = %id, cohost_id = %cohost_id, "evicting a removed cohost failed");
        }

        // Announced after the roster write, so a client that reacts by refetching sees
        // the demoted role rather than the old one. The removed account is included:
        // its client is the one that must stop drawing host controls.
        let mut recipients = vec![actor.id];
        for cohost in existing.iter().filter(|cohost| cohost.is_current()) {
            if cohost.cohost_id != cohost_id && !recipients.contains(&cohost.cohost_id) {
                recipients.push(cohost.cohost_id);
            }
        }
        if !recipients.contains(&cohost_id) {
            recipients.push(cohost_id);
        }
        self.events.cohost_removed(id, cohost_id, &recipients).await;

        Ok(())
    }

    /// `GET /broadcasts/{id}/participants` — the roster.
    ///
    /// # Errors
    ///
    /// [`error::not_found`] for the broadcast, or an invalid cursor as 400.
    #[tracing::instrument(skip_all, fields(broadcast_id = %id))]
    pub async fn participants(
        &self,
        id: Uuid,
        query: &ParticipantQuery,
    ) -> Result<CursorPage<ParticipantListItem>, MenoError> {
        self.require(id).await?;
        let cursor = decode_cursor(query.cursor())?;

        let rows = self
            .repo
            .list_participants(
                id,
                ParticipantFilter {
                    role: query.role,
                    present_only: false,
                    limit_plus_one: query.limit_plus_one(),
                    cursor,
                    order: query.effective_order(),
                },
            )
            .await?;

        let users = self
            .repo
            .find_users(&rows.iter().map(|p| p.participant_id).collect::<Vec<_>>())
            .await?;
        let by_id: std::collections::HashMap<Uuid, UserSummary> =
            users.into_iter().map(|user| (user.id, user)).collect();

        Ok(CursorPage::from_rows(
            rows.iter()
                .map(|participant| ParticipantListItem {
                    id: participant.participant_id,
                    full_name: by_id
                        .get(&participant.participant_id)
                        .map_or("Unknown".to_owned(), |user| user.full_name.clone()),
                    avatar_id: by_id
                        .get(&participant.participant_id)
                        .and_then(|user| user.avatar_id.clone()),
                    avatar_url: by_id
                        .get(&participant.participant_id)
                        .and_then(|user| user.avatar_url.clone()),
                    role: participant.role,
                    joined_at: participant.joined_at,
                    is_joined: participant.is_present(),
                })
                .collect::<Vec<_>>(),
            query.limit(),
            |item| Cursor::from_timestamp_id(item.joined_at, item.id),
        ))
    }

    // ── internals ─────────────────────────────────────────────────────────

    /// A page of broadcasts as list items, with one query for every creator.
    ///
    /// One query per page rather than per row (§9.4). Shared by the feed and the
    /// bookmarks page so the two cannot describe the same broadcast differently.
    async fn project_items(
        &self,
        rows: &[&Broadcast],
    ) -> Result<Vec<BroadcastListItem>, MenoError> {
        let creators = self
            .repo
            .find_users(&rows.iter().map(|row| row.creator_id).collect::<Vec<_>>())
            .await?;
        let by_id: std::collections::HashMap<Uuid, UserSummary> =
            creators.into_iter().map(|user| (user.id, user)).collect();

        Ok(rows
            .iter()
            .map(|row| BroadcastListItem {
                id: row.id,
                title: row.title.clone(),
                description: row.description.clone(),
                time_zone: row.time_zone.clone(),
                image_url: row.image_url.clone(),
                image_id: row.image_id.clone(),
                status: row.status,
                state: row.state(),
                created_at: row.created_at,
                start_time: row.start_time,
                end_time: row.end_time,
                // Stated by the bookmarks page only; a feed row has no saved-at.
                saved_at: None,
                total_participants: row.total_participants,
                creator_id: row.creator_id,
                creator_name: by_id
                    .get(&row.creator_id)
                    .map_or("Unknown".to_owned(), |user| user.full_name.clone()),
                creator_avatar_id: by_id
                    .get(&row.creator_id)
                    .and_then(|user| user.avatar_id.clone()),
                creator_avatar_url: by_id
                    .get(&row.creator_id)
                    .and_then(|user| user.avatar_url.clone()),
            })
            .collect())
    }

    /// The row, or [`error::not_found`].
    async fn require(&self, id: Uuid) -> Result<Broadcast, MenoError> {
        self.repo.find_by_id(id).await?.ok_or_else(error::not_found)
    }

    /// The creator, as a [`UserSummary`].
    ///
    /// # Errors
    ///
    /// [`error::internal`]. Not [`error::user_not_found`]: the row has a foreign key to
    /// `users`, so a missing creator means the database is inconsistent, and a 404 would
    /// blame the client for it.
    async fn creator_of(&self, row: &Broadcast) -> Result<UserSummary, MenoError> {
        self.repo.find_user(row.creator_id).await?.ok_or_else(|| {
            error::internal(
                "load_creator",
                format!("broadcast {} has no creator row", row.id),
            )
        })
    }

    /// What `user_id` may do in `row`'s room: host, cohost, participant or nothing.
    async fn role_for(&self, row: &Broadcast, user_id: Uuid) -> Result<ParticipantRole, MenoError> {
        if row.creator_id == user_id {
            return Ok(ParticipantRole::Host);
        }
        Ok(role_in(
            row,
            &self.repo.list_cohosts(row.id).await?,
            user_id,
        ))
    }

    /// The caller's view of a broadcast, or `None` when they are not a live account.
    ///
    /// # Errors
    ///
    /// [`error::user_not_found`] when the caller id has no live `users` row. It cannot
    /// fall back to "not joined": a deleted account would otherwise be told it is simply
    /// not in the room, which is a different problem with the same fix.
    async fn viewer_for(&self, row: &Broadcast, user: &UserSummary) -> Result<Viewer, MenoError> {
        let role = self.role_for(row, user.id).await?;
        let participant: Option<BroadcastParticipant> =
            self.repo.find_participant(row.id, user.id).await?;

        Ok(Viewer {
            role,
            is_joined: participant.as_ref().is_some_and(|p| p.is_present()),
            // Read from `broadcast_bookmarks`, not inferred: a detail and a list
            // have to agree about the same account's standing, and the table is the
            // only thing that knows it.
            is_bookmarked: self.repo.is_bookmarked(user.id, row.id).await?,
            live_participants_count: self.repo.live_participant_count(row.id).await?,
            time_remaining_seconds: None,
        })
    }

    /// Turn a row plus the caller's facts into a response.
    async fn render(
        &self,
        row: Broadcast,
        creator: Option<UserSummary>,
        viewer: Option<Viewer>,
    ) -> Result<BroadcastResponse, MenoError> {
        self.assemble(&row, creator, viewer).await
    }

    /// The shared half of every response: relations first, then the row.
    async fn assemble(
        &self,
        row: &Broadcast,
        creator: Option<UserSummary>,
        viewer: Option<Viewer>,
    ) -> Result<BroadcastResponse, MenoError> {
        let creator = match creator {
            Some(creator) => creator,
            None => self.creator_of(row).await?,
        };

        let cohosts = self
            .repo
            .list_cohosts(row.id)
            .await?
            .iter()
            .map(|cohost: &BroadcastCohost| cohost.cohost_id)
            .collect::<Vec<_>>();
        let cohost_users = self.repo.find_users(&cohosts).await?;

        BroadcastResponse::new(
            row,
            creator,
            cohost_users
                .into_iter()
                .map(|user| user_summary(user.id, user.full_name, user.avatar_id, user.avatar_url))
                .collect(),
            viewer.as_ref(),
        )
    }

    /// Tell the creator and the current cohosts that a roster row changed.
    ///
    /// The audience is §10.3's for both directions of this event — host and cohosts —
    /// minus the account the frame is about, which is the one client that already knows.
    /// The cohost list is passed in rather than re-read: every caller has just read it to
    /// work out the role, and a second read is a query that can disagree with the first.
    async fn announce_roster_change(
        &self,
        row: &Broadcast,
        cohosts: &[BroadcastCohost],
        participant: ParticipantFrame,
        count: i64,
        actor: Uuid,
    ) {
        let mut recipients = Vec::with_capacity(1 + cohosts.len());
        for id in std::iter::once(row.creator_id).chain(
            cohosts
                .iter()
                .filter(|c| c.is_current())
                .map(|c| c.cohost_id),
        ) {
            if id != actor && !recipients.contains(&id) {
                recipients.push(id);
            }
        }

        if recipients.is_empty() {
            return;
        }

        self.events
            .participant_changed(
                &ParticipantChange {
                    broadcast_id: row.id,
                    participant,
                    count,
                },
                &recipients,
            )
            .await;

        // The header counter, for clients that ignore roster rows and for a poll answer
        // that should not have to invent a participant to update it.
        self.events
            .participant_count_changed(row.id, count, &recipients)
            .await;
    }

    /// The host's last socket closed.
    ///
    /// Starts the abandonment clock and tells the room how long it has. The clock is the
    /// same `abandoned_since` the reaper ends on, so the frame's `gracePeriodInSecs` and
    /// the sweep cannot disagree about the deadline — the reaper counts from this write.
    ///
    /// `disconnect_count` is 1 for this process's first drop. The tiered counter lives in
    /// Redis on `master`; without a shared counter a second drop inside the window would
    /// be indistinguishable from the first, so the conservative tier is used and the
    /// reaper still enforces the same deadline.
    ///
    /// # Errors
    ///
    /// A repository failure. A missing live broadcast is not an error: most sockets
    /// belong to people who are not hosting anything.
    #[tracing::instrument(skip_all, fields(user = %user_id))]
    pub async fn host_disconnected(&self, user_id: Uuid) -> Result<(), MenoError> {
        let Some(row) = self.repo.find_live_by_creator(user_id).await? else {
            return Ok(());
        };

        let disconnect_count = 1_u64;
        let grace_secs = GracePeriodConfig::default().grace_seconds(disconnect_count);
        self.repo.set_abandoned_since(row.id, Some(now())).await?;

        let recipients = self.room_recipients(&row).await;
        self.events
            .host_disconnected(row.id, grace_secs, disconnect_count, &recipients)
            .await;
        Ok(())
    }

    /// The host's socket is back.
    ///
    /// Clears the abandonment clock and tells the room to keep watching. A reconnect
    /// with no clock set is silent: announcing "still here" every time somebody opens a
    /// tab would be a frame per connection for a fact nobody needed.
    ///
    /// # Errors
    ///
    /// A repository failure.
    #[tracing::instrument(skip_all, fields(user = %user_id))]
    pub async fn host_reconnected(&self, user_id: Uuid) -> Result<(), MenoError> {
        let Some(row) = self.repo.find_live_by_creator(user_id).await? else {
            return Ok(());
        };

        let abandoned = self
            .repo
            .list_live()
            .await?
            .into_iter()
            .find(|live| live.id == row.id)
            .and_then(|live| live.abandoned_since);
        if abandoned.is_none() {
            return Ok(());
        }

        self.repo.set_abandoned_since(row.id, None).await?;
        let recipients = self.room_recipients(&row).await;
        self.events.host_reconnected(row.id, &recipients).await;
        Ok(())
    }

    /// Who is in `row`'s room: its creator, its current cohosts, everybody on this
    /// application's own roster, and everybody the media server additionally reports.
    ///
    /// The roster is the important half. Until it was consulted, a listener who joined
    /// over HTTP was a recipient only if LiveKit also knew them — so a participant whose
    /// socket was connected but whose media client was not (a build without a room
    /// server, a media outage, a test client) never heard that the broadcast ended. The
    /// database is the source of truth for who joined; the media server is an extra
    /// source for who is still there.
    ///
    /// The same audience the reaper computes for an end, and degraded the same way: a
    /// media outage, or a roster read that fails, means "the people we know about", not
    /// a failed announcement.
    async fn room_recipients(&self, row: &Broadcast) -> Vec<Uuid> {
        let mut recipients = vec![row.creator_id];

        let cohosts = self.repo.list_cohosts(row.id).await.unwrap_or_default();
        let present = self
            .repo
            .present_participant_ids(row.id)
            .await
            .unwrap_or_default();
        let media = self
            .media
            .room_participants(row.id)
            .await
            .unwrap_or_default();

        for id in cohosts
            .iter()
            .filter(|cohost| cohost.is_current())
            .map(|cohost| cohost.cohost_id)
            .chain(present)
            .chain(media)
        {
            if !recipients.contains(&id) {
                recipients.push(id);
            }
        }

        recipients
    }

    /// Nudge every connected client that its home screen is stale.
    ///
    /// Fired after any mutation that changes what the home sections draw, so a client
    /// does not have to poll to notice a broadcast went live, changed, ended or was
    /// deleted. The frame carries only a timestamp; the client refetches the sections it
    /// already has.
    async fn notify_home(&self) {
        self.events.home_invalidated().await;
    }

    /// Resolve a cohost list, refusing a duplicate and an unknown account.
    async fn resolve_cohosts(
        &self,
        inviter: &Uuid,
        requested: Option<Vec<Uuid>>,
    ) -> Result<Vec<Uuid>, MenoError> {
        let Some(requested) = requested else {
            return Ok(Vec::new());
        };
        if requested.len() > super::dto::MAX_COHOSTS {
            return Err(error::cohost_limit_reached(super::dto::MAX_COHOSTS));
        }

        // One query for the whole list, not one per id (§9.4).
        let found = self.repo.find_users(&requested).await?;
        if found.len() != requested.len() {
            return Err(error::user_not_found());
        }

        if requested.contains(inviter) {
            return Err(error::cannot_add_self_as_cohost());
        }

        Ok(requested)
    }
}

/// Creator-only. Deliberately separate from the "does it exist" check so a reader sees
/// both rules named rather than one combined condition.
fn require_creator(broadcast: &Broadcast, actor: &UserSummary) -> Result<(), MenoError> {
    if broadcast.creator_id == actor.id {
        Ok(())
    } else {
        Err(error::not_creator())
    }
}

/// The summary `end` answers with, for a broadcast that is over.
///
/// Shared by the flow that ends it and the idempotent path that finds it already ended,
/// so a retried End and the original answer cannot describe the same broadcast
/// differently — the duration is derived here, once, from the row.
fn ended_summary(row: &Broadcast, ended_at: time::OffsetDateTime) -> EndBroadcastResponse {
    let duration_secs = row.published_at.map_or(0, |started| {
        ended_at.unix_timestamp() - started.unix_timestamp()
    });

    EndBroadcastResponse {
        broadcast_id: row.id,
        broadcast_title: row.title.clone(),
        broadcast_image_url: row.image_url.clone(),
        creator_id: row.creator_id,
        ended_reason: row.end_reason.unwrap_or(EndReason::Normal),
        ended_at,
        duration_secs,
        total_participants: row.total_participants,
        recording_enabled: row.recording_enabled,
    }
}

/// What `user_id` may do in `broadcast`, given its current cohosts.
///
/// Split out from [`BroadcastService::role_for`] so the flows that need the cohost list
/// for a second reason — join and leave, which also address the roster announcement —
/// compute the role from the list they already have instead of reading it twice.
fn role_in(broadcast: &Broadcast, cohosts: &[BroadcastCohost], user_id: Uuid) -> ParticipantRole {
    if broadcast.creator_id == user_id {
        return ParticipantRole::Host;
    }
    if cohosts
        .iter()
        .any(|cohost| cohost.is_current() && cohost.cohost_id == user_id)
    {
        ParticipantRole::Cohost
    } else {
        ParticipantRole::Participant
    }
}

/// One account's row in a roster announcement.
fn participant_frame(
    user: &UserSummary,
    role: ParticipantRole,
    is_joined: bool,
) -> ParticipantFrame {
    ParticipantFrame {
        id: user.id,
        full_name: user.full_name.clone(),
        avatar_id: user.avatar_id.clone(),
        avatar_url: user.avatar_url.clone(),
        role,
        is_joined,
    }
}

/// Refuse a time zone that is not shaped like an IANA identifier.
///
/// # Why this is a shape check and not a lookup
///
/// `std` has no zone database, and the workspace deliberately does not pull in a tzdb
/// crate: a wrong zone renders a scheduled broadcast at the wrong wall-clock time, and
/// the *cheap* failure — refusing a name that is obviously not a zone — is the one that
/// catches every client bug. A syntactically valid but unknown zone is stored as sent,
/// which is recorded here as a known limitation rather than dressed up: a deployment
/// that needs real resolution wants the tzdb, and that is a dependency decision, not a
/// validation one.
fn check_time_zone(zone: &str) -> Result<(), MenoError> {
    let plausible = zone.split('/').count() == 2
        && zone
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-'));

    if plausible {
        Ok(())
    } else {
        Err(error::invalid_time_zone(zone))
    }
}

/// Decode a `?cursor=` into the keyset boundary, once, at the edge.
fn decode_cursor(cursor: Option<&Cursor>) -> Result<Option<(OffsetDateTime, Uuid)>, MenoError> {
    cursor
        .map(Cursor::to_timestamp_id)
        .transpose()
        .map_err(Into::into)
}

/// A [`UserSummary`] built from a caller the auth middleware already verified.
///
/// The one place an [`AuthUser`](crate::middleware::auth::AuthUser) becomes the
/// broadcast module's own type. Avatars are `None` because the token's claims do not
/// carry them; the avatar columns are read by the repository for the users a response
/// actually lists, and inventing an empty one here would render a blank avatar for the
/// caller on their own broadcast.
#[must_use]
pub fn summary_of(user: &crate::middleware::auth::AuthUser) -> UserSummary {
    user_summary(user.id, user.full_name.clone(), None, None)
}
