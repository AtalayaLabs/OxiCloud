use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

use crate::application::dtos::calendar_dto::{
    CalendarDto, CalendarEventDto, CalendarTodoDto, CreateCalendarDto, CreateEventDto,
    CreateEventICalDto, UpdateCalendarDto, UpdateEventDto,
};
use crate::application::ports::authorization_ports::AuthorizationEngine;
use crate::application::ports::calendar_ports::{
    AccessibleCalendar, CalendarAccess, CalendarObject, CalendarStoragePort, CalendarUseCase,
    UpsertObjectsResult,
};
use crate::common::errors::{DomainError, ErrorKind};
use crate::domain::services::authorization::{Permission, Resource, Role, Subject};
use crate::infrastructure::adapters::calendar_storage_adapter::CalendarStorageAdapter;
use crate::infrastructure::services::pg_acl_engine::PgAclEngine;

/// Calendar service — the CalDAV / REST entry point for every calendar
/// or event operation. Every method routes through `AuthorizationEngine`;
/// the pre-Round-3 `check_calendar_access` bespoke helper is gone.
///
/// Ownership + sharing live entirely in `storage.role_grants`
/// (`resource_type='calendar'`). `caldav.calendars.owner_id` stays for
/// provenance and legacy queries but is no longer consulted for access
/// decisions.
pub struct CalendarService {
    calendar_storage: Arc<CalendarStorageAdapter>,
    /// ReBAC engine — every user-facing method calls `authz.require`
    /// with the appropriate `Permission`. `create_calendar` also
    /// uses it to seed an Owner grant for the caller so the common
    /// "owning my own calendar" case takes a single indexed
    /// role_grants lookup.
    authz: Arc<PgAclEngine>,
}

impl CalendarService {
    pub fn new(calendar_storage: Arc<CalendarStorageAdapter>, authz: Arc<PgAclEngine>) -> Self {
        Self {
            calendar_storage,
            authz,
        }
    }

    /// Parse `calendar_id` and enforce `permission` on `Resource::Calendar(uuid)`.
    /// On denial `authz.require` returns `NotFound` (anti-enum — same
    /// shape as "no such calendar") and emits the `authz.denied` audit
    /// line. Returns the parsed UUID on success so the caller doesn't
    /// have to parse it a second time.
    async fn require_calendar_perm(
        &self,
        calendar_id: &str,
        caller_id: Uuid,
        permission: Permission,
    ) -> Result<Uuid, DomainError> {
        let uuid = Uuid::parse_str(calendar_id)
            .map_err(|_| DomainError::new(ErrorKind::InvalidInput, "Calendar", "Invalid ID"))?;
        self.authz
            .require(
                Subject::User(caller_id),
                permission,
                Resource::Calendar(uuid),
            )
            .await?;
        Ok(uuid)
    }

    /// Check `permission` on a calendar without throwing. Used by the
    /// read paths that also allow a public-calendar bypass — they need
    /// a bool, not a `Result<(), NotFound>`.
    async fn has_calendar_perm(
        &self,
        calendar_id: &str,
        caller_id: Uuid,
        permission: Permission,
    ) -> Result<bool, DomainError> {
        let uuid = Uuid::parse_str(calendar_id)
            .map_err(|_| DomainError::new(ErrorKind::InvalidInput, "Calendar", "Invalid ID"))?;
        self.authz
            .check(
                Subject::User(caller_id),
                permission,
                Resource::Calendar(uuid),
            )
            .await
    }

    /// A missing calendar must refuse before the permission lookup gets
    /// a say. The engine would answer "no grant" for an id that never
    /// existed — the same refusal for a different reason — but the two
    /// are worth keeping apart, and this fetch is what the public-flag
    /// read used to ride along on.
    ///
    /// Kept as its own step rather than folded into `has_calendar_perm`
    /// because the error *subject* differs by caller: an event lookup
    /// reports the event it was asked for, a calendar lookup the
    /// calendar.
    async fn require_calendar_exists(&self, calendar_id: &str) -> Result<(), DomainError> {
        self.calendar_storage.get_calendar(calendar_id).await?;
        Ok(())
    }

    /// The caller's access level on a calendar they are already known
    /// to see. Walks [`CalendarAccess::GATES`] strongest first against
    /// the engine, so an Owner costs one (cached) check and the
    /// engine's global gates — migration read-only — are reflected.
    async fn calendar_access(
        &self,
        calendar_id: Uuid,
        caller_id: Uuid,
    ) -> Result<CalendarAccess, DomainError> {
        for (permission, access) in CalendarAccess::GATES {
            if self
                .authz
                .check(
                    Subject::User(caller_id),
                    permission,
                    Resource::Calendar(calendar_id),
                )
                .await?
            {
                return Ok(access);
            }
        }
        Ok(CalendarAccess::Read)
    }
}

impl CalendarUseCase for CalendarService {
    async fn resolve_dav_uri(
        &self,
        dav_uri: &str,
        user_id: Uuid,
    ) -> Result<Option<Uuid>, DomainError> {
        self.calendar_storage
            .find_calendar_id_by_dav_uri(user_id, dav_uri)
            .await
    }

    async fn create_calendar(
        &self,
        calendar: CreateCalendarDto,
        user_id: Uuid,
    ) -> Result<CalendarDto, DomainError> {
        // No pre-write gate: creating a calendar is a personal act
        // (like creating a folder in your own drive). Storage stamps
        // `owner_id = user_id`; we then seed an Owner role_grant so
        // the engine's cache warms on first-read.
        //
        // TODO(#853): this method has exactly ONE caller today —
        // `handle_mkcalendar`, under `require_internal_user_layer` on
        // the `/caldav` nest — so an external cannot reach it. The
        // moment the calendars REST API lands (PR #853: `POST
        // /api/calendars`, events), wire the SAME per-route gate the
        // address-book and playlist creates got in `routes.rs`, or an
        // invited guest owns calendars on an instance where externals
        // are supposed to own nothing. Pin it in
        // `tests/api/external_users.hurl` next to 11k/11l.
        //
        // The honest fix is a gate HERE rather than a third copy in the
        // router — AGENTS.md puts AuthZ in the service layer — but
        // `CalendarService` holds no handle that can resolve a user, so
        // that waits for a user port on this service.
        let created = self
            .calendar_storage
            .create_calendar(calendar, user_id)
            .await?;
        let calendar_uuid = Uuid::parse_str(&created.id).map_err(|_| {
            DomainError::internal_error("Calendar", "storage returned invalid calendar id")
        })?;
        // MKCALENDAR may name the UUID of a deleted calendar, and
        // `role_grants` has no FK to `caldav.calendars` (cross-schema), so a
        // grant the delete failed to revoke would apply to this new
        // calendar. Start from no grants at all before seeding the Owner.
        self.authz
            .revoke_all_for_resource(Resource::Calendar(calendar_uuid))
            .await?;
        // `set_role` is idempotent on the `(subject, resource)` unique
        // key — a re-run (rare — only if storage retried) is a no-op.
        // `granted_by = user_id` is the self-seeded creation event.
        self.authz
            .set_role(
                user_id,
                Subject::User(user_id),
                Role::Owner,
                Resource::Calendar(calendar_uuid),
                None,
            )
            .await?;
        Ok(created)
    }

    async fn update_calendar(
        &self,
        calendar_id: &str,
        update: UpdateCalendarDto,
        user_id: Uuid,
    ) -> Result<CalendarDto, DomainError> {
        // `Manage`, not `Update`: the name, colour and description are
        // the calendar's own properties, shown to every member. An
        // Editor edits the calendar's content, not how it presents to
        // everyone else (#776).
        self.require_calendar_perm(calendar_id, user_id, Permission::Manage)
            .await?;
        self.calendar_storage
            .update_calendar(calendar_id, update)
            .await
    }

    async fn delete_calendar(&self, calendar_id: &str, user_id: Uuid) -> Result<(), DomainError> {
        let uuid = self
            .require_calendar_perm(calendar_id, user_id, Permission::Delete)
            .await?;
        self.calendar_storage.delete_calendar(calendar_id).await?;
        // Wipe every grant on this calendar. The storage DELETE won't
        // cascade to `storage.role_grants` — the legacy
        // `caldav.calendar_shares` had an FK, `role_grants` doesn't (it's
        // cross-schema). The calendar is gone either way, so a failure is
        // logged rather than returned; `create_calendar` clears the grants
        // again before a MKCALENDAR re-uses this UUID.
        if let Err(e) = self
            .authz
            .revoke_all_for_resource(Resource::Calendar(uuid))
            .await
        {
            tracing::warn!(
                calendar_id = %uuid,
                error = %e,
                "calendar deleted, but revoking its grants failed",
            );
        }
        Ok(())
    }

    async fn get_calendar(
        &self,
        calendar_id: &str,
        user_id: Uuid,
    ) -> Result<CalendarDto, DomainError> {
        let calendar = self.calendar_storage.get_calendar(calendar_id).await?;
        // `check` returns bool rather than throwing, so the refusal is
        // shaped here.
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Calendar", calendar_id));
        }
        Ok(calendar)
    }

    async fn get_calendar_with_access(
        &self,
        calendar_id: &str,
        user_id: Uuid,
    ) -> Result<AccessibleCalendar, DomainError> {
        let calendar = self.get_calendar(calendar_id, user_id).await?;
        let uuid = Uuid::parse_str(calendar_id)
            .map_err(|_| DomainError::new(ErrorKind::InvalidInput, "Calendar", "Invalid ID"))?;
        let access = self.calendar_access(uuid, user_id).await?;
        Ok(AccessibleCalendar { calendar, access })
    }

    async fn list_my_calendars(
        &self,
        user_id: Uuid,
    ) -> Result<Vec<AccessibleCalendar>, DomainError> {
        // Post-Round-3 semantics: every calendar the caller has any
        // grant on — owned + shared, one union. The pre-Round-3
        // `list_calendars_by_owner` returned owner-only; shared
        // calendars never surfaced through this method. See
        // `docs/plan/caldav-carddav-migration-to-authz.md`.
        let grants = self
            .authz
            .list_incoming_grants(Subject::User(user_id))
            .await?;

        // Deduplicate — a user can hold multiple grants on the same
        // calendar (direct + group-inherited). One DTO per resource,
        // at the strongest level any of the grants confers. The access
        // level is read off the grants already in hand rather than
        // re-asked of the engine: this runs on every CalDAV discovery
        // poll, and K calendars × 3 checks would be a per-row query on
        // a hot path. Expired grants are skipped — the engine no
        // longer honours them, so neither may the listing.
        let mut access_by_id: HashMap<Uuid, CalendarAccess> = HashMap::new();
        for grant in grants {
            if grant.is_expired() {
                continue;
            }
            if let Resource::Calendar(id) = grant.resource {
                let access = CalendarAccess::from_role(grant.role);
                access_by_id
                    .entry(id)
                    .and_modify(|a| *a = (*a).max(access))
                    .or_insert(access);
            }
        }

        // Hydrate DTOs in ONE `= ANY` round-trip (was one point SELECT
        // per accessible calendar — K serial round-trips on every
        // CalDAV discovery poll). Missing rows (deleted/trashed race)
        // drop out of the result set instead of erroring, so a
        // lifecycle-race still doesn't turn a PROPFIND into a 5xx.
        let ids: Vec<Uuid> = access_by_id.keys().copied().collect();
        let calendars = self.calendar_storage.get_calendars_by_ids(&ids).await?;
        Ok(calendars
            .into_iter()
            .filter_map(|calendar| {
                let id = Uuid::parse_str(&calendar.id).ok()?;
                let access = *access_by_id.get(&id)?;
                Some(AccessibleCalendar { calendar, access })
            })
            .collect())
    }

    async fn create_event(
        &self,
        event: CreateEventDto,
        user_id: Uuid,
    ) -> Result<CalendarEventDto, DomainError> {
        self.require_calendar_perm(&event.calendar_id, user_id, Permission::Create)
            .await?;
        self.calendar_storage.create_event(event).await
    }

    async fn create_event_from_ical(
        &self,
        event: CreateEventICalDto,
        user_id: Uuid,
    ) -> Result<CalendarEventDto, DomainError> {
        self.require_calendar_perm(&event.calendar_id, user_id, Permission::Create)
            .await?;
        self.calendar_storage.create_event_from_ical(event).await
    }

    async fn upsert_ical_objects(
        &self,
        event: CreateEventICalDto,
        user_id: Uuid,
    ) -> Result<UpsertObjectsResult, DomainError> {
        // `Create` admits the PUT at all (Contributor and up). Whether
        // it may REPLACE an existing object is a separate question:
        // that is modifying someone else's entry, which needs `Update`
        // (Editor and up). A caller without it gets the insert-only
        // mode, where storage refuses any already-taken UID before
        // writing anything (#776).
        let uuid = self
            .require_calendar_perm(&event.calendar_id, user_id, Permission::Create)
            .await?;
        let may_replace = self
            .has_calendar_perm(&event.calendar_id, user_id, Permission::Update)
            .await?;
        match self
            .calendar_storage
            .upsert_ical_objects(event, may_replace)
            .await
        {
            Err(e) if !may_replace && e.kind == ErrorKind::AlreadyExists => {
                // Surface the refusal through the engine so it carries
                // the canonical `authz.denied` audit line and the
                // graduated shape (the caller can read the calendar →
                // 403). Should a grant have landed in between, the
                // require passes and the conflict is reported as-is;
                // the client's retry then takes the replace path.
                self.authz
                    .require(
                        Subject::User(user_id),
                        Permission::Update,
                        Resource::Calendar(uuid),
                    )
                    .await?;
                Err(e)
            }
            result => result,
        }
    }

    async fn update_event(
        &self,
        event_id: &str,
        update: UpdateEventDto,
        user_id: Uuid,
    ) -> Result<CalendarEventDto, DomainError> {
        // Only the owning calendar id is needed for the gate — skip the
        // full event hydration (`ical_data` can run to tens of KB).
        let calendar_id = self
            .calendar_storage
            .calendar_id_for_event(event_id)
            .await?;
        self.require_calendar_perm(&calendar_id, user_id, Permission::Update)
            .await?;
        self.calendar_storage.update_event(event_id, update).await
    }

    async fn delete_event(&self, event_id: &str, user_id: Uuid) -> Result<(), DomainError> {
        let calendar_id = self
            .calendar_storage
            .calendar_id_for_event(event_id)
            .await?;
        // `Update`, not `Delete`: removing an event is editing the
        // calendar's content (Editor). `Delete` on a calendar means
        // deleting the calendar itself, which only its Owner may (#776).
        self.require_calendar_perm(&calendar_id, user_id, Permission::Update)
            .await?;

        let event = self.calendar_storage.get_event(event_id).await?;
        if event.recurrence_id.is_some() {
            // Deleting one override removes only that occurrence; the
            // master and the rest of the series stay.
            return self.calendar_storage.delete_event(event_id).await;
        }

        // A master owns the whole recurrence set: every row carrying a
        // RECURRENCE-ID for the same UID is an override of it. Deleting
        // only the master used to leave those rows behind, and the SPA
        // renders an override without its master as a standalone event.
        let rows = self
            .calendar_storage
            .find_events_by_ical_uids(&event.calendar_id, std::slice::from_ref(&event.ical_uid))
            .await?;
        for row in rows {
            self.calendar_storage.delete_event(&row.id).await?;
        }
        Ok(())
    }

    async fn get_event(
        &self,
        event_id: &str,
        user_id: Uuid,
    ) -> Result<CalendarEventDto, DomainError> {
        let event = self.calendar_storage.get_event(event_id).await?;
        self.require_calendar_exists(&event.calendar_id).await?;
        let allowed = self
            .has_calendar_perm(&event.calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Event", event_id));
        }
        Ok(event)
    }

    async fn get_event_by_ical_uid(
        &self,
        calendar_id: &str,
        ical_uid: &str,
        user_id: Uuid,
    ) -> Result<Option<CalendarEventDto>, DomainError> {
        self.require_calendar_exists(calendar_id).await?;
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Calendar", calendar_id));
        }
        self.calendar_storage
            .find_event_by_ical_uid(calendar_id, ical_uid)
            .await
    }

    async fn get_events_by_ical_uids(
        &self,
        calendar_id: &str,
        ical_uids: &[String],
        user_id: Uuid,
    ) -> Result<Vec<CalendarEventDto>, DomainError> {
        self.require_calendar_exists(calendar_id).await?;
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Calendar", calendar_id));
        }
        if ical_uids.is_empty() {
            return Ok(Vec::new());
        }
        self.calendar_storage
            .find_events_by_ical_uids(calendar_id, ical_uids)
            .await
    }

    async fn list_events(
        &self,
        calendar_id: &str,
        limit: Option<i64>,
        offset: Option<i64>,
        user_id: Uuid,
    ) -> Result<Vec<CalendarEventDto>, DomainError> {
        self.require_calendar_exists(calendar_id).await?;
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Calendar", calendar_id));
        }
        if limit.is_some() || offset.is_some() {
            let limit = limit.unwrap_or(100);
            let offset = offset.unwrap_or(0);
            self.calendar_storage
                .list_events_by_calendar_paginated(calendar_id, limit, offset)
                .await
        } else {
            self.calendar_storage
                .list_events_by_calendar(calendar_id)
                .await
        }
    }

    async fn stream_events_uid_order(
        &self,
        calendar_id: &str,
        user_id: Uuid,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<CalendarEventDto, DomainError>>,
        DomainError,
    > {
        // Same Read gate as `list_events`, checked ONCE before the
        // cursor opens — the stream itself carries no further authz
        // (single request, same caller, same resource).
        self.require_calendar_exists(calendar_id).await?;
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Calendar", calendar_id));
        }
        Ok(self.calendar_storage.stream_events_uid_order(calendar_id))
    }

    async fn get_events_in_range(
        &self,
        calendar_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        user_id: Uuid,
    ) -> Result<Vec<CalendarEventDto>, DomainError> {
        self.require_calendar_exists(calendar_id).await?;
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Calendar", calendar_id));
        }
        self.calendar_storage
            .get_events_in_time_range(calendar_id, &start, &end)
            .await
    }

    // ─── Todo (VTODO) operations — #754 ──────────────────────────
    // Same authz patterns as the event methods: public-calendar bypass
    // or `Permission::Read` on reads, `Permission::Update` on deletes.

    async fn get_todo_by_ical_uid(
        &self,
        calendar_id: &str,
        ical_uid: &str,
        user_id: Uuid,
    ) -> Result<Option<CalendarTodoDto>, DomainError> {
        self.require_calendar_exists(calendar_id).await?;
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Calendar", calendar_id));
        }
        self.calendar_storage
            .find_todo_by_ical_uid(calendar_id, ical_uid)
            .await
    }

    async fn get_todos_by_ical_uids(
        &self,
        calendar_id: &str,
        ical_uids: &[String],
        user_id: Uuid,
    ) -> Result<Vec<CalendarTodoDto>, DomainError> {
        self.require_calendar_exists(calendar_id).await?;
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Calendar", calendar_id));
        }
        if ical_uids.is_empty() {
            return Ok(Vec::new());
        }
        self.calendar_storage
            .find_todos_by_ical_uids(calendar_id, ical_uids)
            .await
    }

    async fn get_todos_in_range(
        &self,
        calendar_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        user_id: Uuid,
    ) -> Result<Vec<CalendarTodoDto>, DomainError> {
        self.require_calendar_exists(calendar_id).await?;
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Calendar", calendar_id));
        }
        self.calendar_storage
            .get_todos_in_time_range(calendar_id, &start, &end)
            .await
    }

    async fn stream_todos_uid_order(
        &self,
        calendar_id: &str,
        user_id: Uuid,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<CalendarTodoDto, DomainError>>,
        DomainError,
    > {
        // Same Read gate as `get_todos_in_range`, checked ONCE before
        // the cursor opens — the stream itself carries no further
        // authz (single request, same caller, same resource).
        self.require_calendar_exists(calendar_id).await?;
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            return Err(DomainError::not_found("Calendar", calendar_id));
        }
        Ok(self.calendar_storage.stream_todos_uid_order(calendar_id))
    }

    async fn delete_todo(&self, todo_id: &str, user_id: Uuid) -> Result<(), DomainError> {
        let calendar_id = self.calendar_storage.calendar_id_for_todo(todo_id).await?;
        // Same as `delete_event`: deleting an object is a content edit.
        self.require_calendar_perm(&calendar_id, user_id, Permission::Update)
            .await?;
        self.calendar_storage.delete_todo(todo_id).await
    }

    async fn get_object_by_ical_uid(
        &self,
        calendar_id: &str,
        ical_uid: &str,
        user_id: Uuid,
    ) -> Result<Option<CalendarObject>, DomainError> {
        // The Read gate runs ONCE here, then both lookups reuse it.
        // Calling `get_event_by_ical_uid` and then `get_todo_by_ical_uid`
        // — what the handlers did — fetched the calendar and evaluated
        // the permission twice for a single resource, and left two
        // copies of the rule to keep in agreement.
        self.require_calendar_exists(calendar_id).await?;
        let allowed = self
            .has_calendar_perm(calendar_id, user_id, Permission::Read)
            .await?;
        if !allowed {
            // NotFound, not AccessDenied: a caller must not learn that a
            // calendar exists by the shape of the refusal.
            return Err(DomainError::not_found("Calendar", calendar_id));
        }

        // Events first, then tasks. A UID is unique per calendar across
        // both kinds, so the order is a cost choice, not a semantic one:
        // events are the overwhelmingly common case.
        if let Some(event) = self
            .calendar_storage
            .find_event_by_ical_uid(calendar_id, ical_uid)
            .await?
        {
            return Ok(Some(CalendarObject::Event(event)));
        }
        Ok(self
            .calendar_storage
            .find_todo_by_ical_uid(calendar_id, ical_uid)
            .await?
            .map(CalendarObject::Todo))
    }

    async fn delete_object(
        &self,
        object: &CalendarObject,
        user_id: Uuid,
    ) -> Result<(), DomainError> {
        // Delegates rather than inlining: each arm re-derives the owning
        // calendar from the row id and re-checks Update. That second gate
        // is deliberate defence in depth — the resolve above proved Read
        // on the calendar named in the URL, not Update on the calendar
        // the object actually belongs to.
        match object {
            CalendarObject::Event(event) => self.delete_event(&event.id, user_id).await,
            CalendarObject::Todo(todo) => self.delete_todo(&todo.id, user_id).await,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// DefaultCalendarLifecycleHook
//
// Ensures every internal user has at least one owned calendar so CalDAV
// clients (Thunderbird, Apple Calendar, DAVx⁵, Gnome Calendar) succeed at
// their PROPFIND-based calendar discovery on first connect. Without this,
// a fresh user's calendar home collection is empty and every mainstream
// client returns "no calendars found" rather than offering to create one
// (see AtalayaLabs/OxiCloud#545).
//
// Idempotency: keyed on "user owns at least one calendar" via
// `list_calendars_by_owner`. If the user has any owned calendar — whether
// auto-provisioned by an earlier run, manually created by the user, or
// migrated in from another source — the hook skips. A user who deletes
// their only calendar gets a fresh default on next login (Nextcloud-style
// safety-net), matching `PersonalDriveLifecycleHook`. If they don't want
// a default, they're free to leave one they never open — it's an entry
// in a list, not a bill.
//
// Skips `is_external = true`. External users don't own resources; they
// only receive shares. When an external is later upgraded to internal via
// `POST /api/auth/upgrade-to-internal`, `on_upgraded_to_internal` fires
// and provisions the default at that point.
// ─────────────────────────────────────────────────────────────────────────────

use crate::application::ports::user_lifecycle::{DeletionMode, LogoutReason, UserLifecycleHook};
use crate::domain::entities::user::User;
use async_trait::async_trait;

pub struct DefaultCalendarLifecycleHook {
    calendar_storage: Arc<CalendarStorageAdapter>,
    /// Concrete engine — same reasoning as `PersonalDriveLifecycleHook`:
    /// `AuthorizationEngine` isn't dyn-compatible (native async-fn-in-
    /// trait), so we hold the concrete `PgAclEngine`.
    authorization: Arc<PgAclEngine>,
    /// Display name for the default calendar. Matches the Nextcloud
    /// convention so switching users don't notice the difference.
    /// Not user-visible-only — CalDAV clients render this string.
    default_name: String,
}

impl DefaultCalendarLifecycleHook {
    pub fn new(
        calendar_storage: Arc<CalendarStorageAdapter>,
        authorization: Arc<PgAclEngine>,
    ) -> Self {
        Self {
            calendar_storage,
            authorization,
            // "Personal" mirrors the Nextcloud default. Kept as a
            // struct field so a future `OXICLOUD_DEFAULT_CALENDAR_NAME`
            // env var can override without touching the hook body.
            default_name: "Personal".to_string(),
        }
    }

    /// Idempotent provisioning. Shared by `on_user_created`,
    /// `on_user_login` (safety-net for pre-existing users), and
    /// `on_upgraded_to_internal` (external → internal promotion).
    async fn provision_if_needed(&self, user: &User) -> Result<(), DomainError> {
        if user.is_external() {
            return Ok(());
        }

        // Ownership-based idempotency check (see hook docstring for
        // the design rationale). Whether the existing calendar was
        // auto-provisioned by a prior run, manually created by the
        // user, or migrated in, we respect it and skip. `EXISTS`
        // short-circuits at the first owned row instead of hydrating them
        // all just to test emptiness — this runs on EVERY login
        // (benches/ROUND13.md §Q2).
        let has_calendar = self
            .calendar_storage
            .has_owned_calendar(user.id())
            .await
            .map_err(|e| {
                DomainError::internal_error(
                    "DefaultCalendarHook",
                    format!("has_owned_calendar: {e}"),
                )
            })?;
        if has_calendar {
            return Ok(());
        }

        // Provision. Two writes: calendar row + Owner role_grant. The
        // Owner grant makes the CalDAV engine's grant lookup on first
        // read a cache hit, matching the pattern in
        // `CalendarService::create_calendar`.
        let dto = CreateCalendarDto {
            dav_uri: None,
            name: self.default_name.clone(),
            description: None,
            color: None,
        };
        let created = self
            .calendar_storage
            .create_calendar(dto, user.id())
            .await
            .map_err(|e| {
                DomainError::internal_error("DefaultCalendarHook", format!("create_calendar: {e}"))
            })?;
        let calendar_uuid = Uuid::parse_str(&created.id).map_err(|_| {
            DomainError::internal_error(
                "DefaultCalendarHook",
                "storage returned invalid calendar id",
            )
        })?;
        self.authorization
            .set_role(
                user.id(),
                Subject::User(user.id()),
                Role::Owner,
                Resource::Calendar(calendar_uuid),
                None,
            )
            .await?;

        tracing::info!(
            target: "user_lifecycle",
            hook = "default_calendar",
            user_id = %user.id(),
            calendar_id = %calendar_uuid,
            "Default calendar provisioned"
        );
        Ok(())
    }
}

#[async_trait]
impl UserLifecycleHook for DefaultCalendarLifecycleHook {
    fn name(&self) -> &'static str {
        "default_calendar"
    }

    async fn on_user_created(&self, user: &User) -> Result<(), DomainError> {
        self.provision_if_needed(user).await
    }

    /// Safety-net: fires on every login, provisions if the user has no
    /// owned calendar. This is what fixes pre-existing users after the
    /// hook ships — no data migration needed, they get their default on
    /// their next login. Same pattern as `PersonalDriveLifecycleHook`.
    async fn on_user_login(&self, user: &User) -> Result<(), DomainError> {
        self.provision_if_needed(user).await
    }

    /// External → internal upgrade. At creation the user was external
    /// (guarded off in `provision_if_needed`); now they're internal
    /// and eligible for a default calendar.
    async fn on_upgraded_to_internal(&self, user: &User) -> Result<(), DomainError> {
        self.provision_if_needed(user).await
    }

    async fn on_user_logout(&self, _user: &User, _reason: LogoutReason) -> Result<(), DomainError> {
        Ok(())
    }

    async fn on_user_deleted(
        &self,
        _user: &User,
        _mode: DeletionMode,
        _tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<(), DomainError> {
        // `caldav.calendars.owner_id` has ON DELETE CASCADE on
        // `auth.users(id)`, and calendar_events cascade off calendar.
        // The trigger on `role_grants` reaps the token grants. No
        // hook-side cleanup needed.
        Ok(())
    }
}
