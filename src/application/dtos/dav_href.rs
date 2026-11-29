//! Hrefs of DAV collections (calendars, address books) in a listing.
//!
//! A collection is created at its Request-URI (RFC 4918 §9.3) and stores the
//! segment as `dav_uri`; the home listing (`calendar-home-set` /
//! `addressbook-home-set`, where clients discover collections) must echo it,
//! or a URL-keyed client (vdirsyncer, DAVx5) sees the collection it created
//! vanish and an unknown one appear. The `/caldav/` root listing keeps id
//! hrefs: a named segment only resolves under the owner's home.

/// The segment a collection is listed under in `caller_id`'s DAV home: the
/// owner gets its `dav_uri`; anyone it is shared with gets the id, since names
/// are owner-scoped and the owner's `work` must not collide with the
/// sharee's own.
pub fn href_segment<'a>(id: &'a str, owner_id: &str, dav_uri: &'a str, caller_id: &str) -> &'a str {
    if owner_id == caller_id && !dav_uri.is_empty() {
        dav_uri
    } else {
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "6f1c2e8a-2b4d-4c3e-9a1b-0d2e3f4a5b6c";

    #[test]
    fn owner_sees_its_dav_uri_sharee_sees_the_id() {
        assert_eq!(href_segment(ID, "alice", "work", "alice"), "work");
        assert_eq!(href_segment(ID, "alice", "work", "bob"), ID);
        // Default / unset dav_uri falls back to the id.
        assert_eq!(href_segment(ID, "alice", "", "alice"), ID);
    }
}
