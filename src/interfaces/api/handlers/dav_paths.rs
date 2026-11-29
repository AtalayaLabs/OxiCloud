use uuid::Uuid;

/// Percent-decode a DAV path segment by segment (#315).
///
/// Decoding the whole path before splitting turned `a%2Fb` into the nested
/// path `a/b`. Names cannot contain `/` or `\` anyway
/// (`path_service::validate_storage_name`), so a segment that decodes to
/// either is refused; callers map the error to 400. Invalid UTF-8 is
/// refused too instead of being decoded lossily.
pub(crate) fn decode_and_validate_path(encoded_path: &str) -> Result<String, &'static str> {
    encoded_path
        .split('/')
        .map(|seg| {
            let d = percent_encoding::percent_decode_str(seg)
                .decode_utf8()
                .map_err(|_| "invalid UTF-8 in path")?;
            if d.contains(['/', '\\']) {
                return Err("path segment decodes to '/' or '\\'");
            }
            Ok(d.into_owned())
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|v| v.join("/"))
}

/// Where a DAV collection create (MKCALENDAR, CardDAV extended MKCOL) puts
/// its collection, and how later requests find it again.
///
/// RFC 4918 §9.3 / RFC 4791 §5.3.1: the collection is created AT the
/// Request-URI. Collections are keyed by UUID, and every lookup parses the
/// collection segment as one, so creating under a fresh server UUID left the
/// new collection unreachable at the URI the client chose: a CardDAV PUT into
/// it got 400 and a retried MKCALENDAR made a second calendar.
///
/// A client-chosen UUID segment (DAVx5, Apple) is used as the id verbatim. Any
/// other segment (`work`, Evolution's generated uids) maps to an id derived
/// from the caller and the segment, so the same URI names the same collection
/// on every request without a schema change.
///
/// A v8 UUID segment is derived again rather than taken verbatim:
/// v8 is what [`derived_collection_id`] mints, and its inputs (a user id and a
/// name like `work`) are guessable. Taking one verbatim would let another
/// user probe "does alice have a calendar called work" through the 405.
/// Clients mint v4 (random), so none of them sends one.
pub(crate) fn collection_id_for_create(protocol: &str, owner_id: Uuid, segment: &str) -> Uuid {
    match Uuid::parse_str(segment) {
        Ok(id) if id.get_version_num() != 8 => id,
        _ => derived_collection_id(protocol, owner_id, segment),
    }
}

/// A create whose id is taken answers 405, not the 409 `AlreadyExists`
/// maps to elsewhere: RFC 4918 §9.3.1, and what a retried MKCALENDAR must
/// see instead of a second collection.
pub(crate) fn collection_create_error(
    e: crate::domain::errors::DomainError,
) -> crate::interfaces::errors::AppError {
    use crate::interfaces::errors::AppError;
    if e.kind == crate::domain::errors::ErrorKind::AlreadyExists {
        AppError::method_not_allowed("A collection already exists at this URI")
    } else {
        AppError::from(e)
    }
}

fn derived_collection_id(protocol: &str, owner_id: Uuid, segment: &str) -> Uuid {
    let mut h = blake3::Hasher::new();
    h.update(b"oxicloud-dav-collection\0");
    h.update(protocol.as_bytes());
    h.update(b"\0");
    h.update(owner_id.as_bytes());
    h.update(segment.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&h.finalize().as_bytes()[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

/// Rewrite the collection segment of `{username}/{collection}[/{member}]` to
/// its UUID (see [`collection_id_for_create`]) so the handlers, which accept
/// UUIDs only, address the collection the client created. Paths whose first
/// segment is already a collection UUID, the bare home, and `principals/...`
/// are returned unchanged.
pub(crate) fn resolve_collection_path<'a>(
    protocol: &str,
    owner_id: Uuid,
    path: &'a str,
) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    let mut parts = path.splitn(3, '/');
    let (Some(first), Some(collection)) = (parts.next(), parts.next()) else {
        return Cow::Borrowed(path);
    };
    if first == "principals"
        || collection.is_empty()
        || Uuid::parse_str(first).is_ok()
        || Uuid::parse_str(collection).is_ok()
    {
        return Cow::Borrowed(path);
    }
    let id = derived_collection_id(protocol, owner_id, collection);
    Cow::Owned(match parts.next() {
        Some(member) => format!("{first}/{id}/{member}"),
        None => format!("{first}/{id}"),
    })
}

/// The segment a collection create targets: `{collection}` or
/// `{username}/{collection}`. The caller's own home (`""`, `{username}`)
/// already exists → 405; collections do not nest → 409.
///
/// A bare `{collection}` maps to the same id as `{username}/{collection}`,
/// since the derived id ignores the username segment.
pub(crate) fn collection_create_segment<'a>(
    path: &'a str,
    username: &str,
) -> Result<&'a str, crate::interfaces::errors::AppError> {
    use crate::interfaces::errors::AppError;
    let exists = || AppError::method_not_allowed("The collection home already exists");
    let segments: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    match segments.as_slice() {
        [""] => Err(exists()),
        [home] if *home == username => Err(exists()),
        ["principals", ..] => Err(AppError::forbidden("Cannot create a collection here")),
        [only] => Ok(only),
        [_, collection] if !collection.is_empty() => Ok(collection),
        _ => Err(AppError::conflict("Collections cannot be nested")),
    }
}

/// Refuse a same-drive MOVE/COPY whose source and destination overlap
/// (#906): to itself → 403 (RFC 4918 §9.8.5), into its own subtree or onto
/// its own ancestor → 409. Must run before any `Overwrite: T` delete.
pub(crate) fn move_copy_overlap_error(
    src: &str,
    dst: &str,
) -> Option<crate::interfaces::errors::AppError> {
    use crate::interfaces::errors::AppError;
    let (src, dst) = (src.trim_matches('/'), dst.trim_matches('/'));
    let inside = |inner: &str, outer: &str| {
        outer.is_empty()
            || inner
                .strip_prefix(outer)
                .is_some_and(|r| r.starts_with('/'))
    };
    if src == dst {
        Some(AppError::forbidden(
            "Source and destination are the same resource",
        ))
    } else if inside(dst, src) || inside(src, dst) {
        Some(AppError::conflict("Source and destination overlap"))
    } else {
        None
    }
}

/// Keep collection/member hrefs in the alias the client used. Discovery may
/// lead clients through `/{username}/{collection_id}/`; dropping that prefix
/// makes a successfully uploaded member disappear from a URL-based sync view.
/// `path` is the original encoded URI path and `collection_id` is the collection
/// already resolved by the handler, including for member requests. Retain the
/// requested encoding as well: `user%40example.com` must not become another URL.
pub(super) fn collection_href(protocol: &str, path: &str, collection_id: &str) -> String {
    collection_href_with_base(
        crate::common::config::server_base_path(),
        protocol,
        path,
        collection_id,
    )
}

fn collection_href_with_base(
    base: &str,
    protocol: &str,
    path: &str,
    collection_id: &str,
) -> String {
    let prefix = format!("/{protocol}/");
    // The protocol router and path parser have already accepted this path.
    // Axum may have stripped a deployment prefix; the configured base below
    // supplies it once in either case.
    let relative = path.split_once(&prefix).map_or(path, |(_, rest)| rest);
    let mut segments = relative.split('/');
    let first = segments.next().unwrap_or(relative);
    let collection_path =
        if percent_encoding::percent_decode_str(first).decode_utf8_lossy() == collection_id {
            first.to_string()
        } else {
            format!("{first}/{}", segments.next().unwrap_or(collection_id))
        };
    format!("{base}/{protocol}/{collection_path}/")
}

#[cfg(test)]
mod move_copy_overlap_tests {
    //! #906: `MOVE /f/sub → /f` with `Overwrite: T` wiped `/f` before failing.
    use super::move_copy_overlap_error;
    use axum::http::StatusCode;

    fn status(src: &str, dst: &str) -> Option<StatusCode> {
        move_copy_overlap_error(src, dst).map(|e| e.status_code)
    }

    #[test]
    fn same_resource_is_forbidden_even_with_trailing_slash() {
        assert_eq!(
            status("Personal/f", "Personal/f"),
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            status("Personal/f/", "Personal/f"),
            Some(StatusCode::FORBIDDEN)
        );
    }

    #[test]
    fn destination_inside_source_conflicts() {
        assert_eq!(
            status("Personal/a", "Personal/a/b"),
            Some(StatusCode::CONFLICT)
        );
    }

    #[test]
    fn destination_is_ancestor_of_source_conflicts() {
        assert_eq!(
            status("Personal/f/sub", "Personal/f"),
            Some(StatusCode::CONFLICT)
        );
        assert_eq!(
            status("Personal/f/sub", "Personal"),
            Some(StatusCode::CONFLICT)
        );
    }

    #[test]
    fn sibling_with_common_prefix_is_allowed() {
        assert_eq!(status("Personal/a", "Personal/ab"), None);
        assert_eq!(status("Personal/ab", "Personal/a"), None);
        assert_eq!(status("Personal/a.txt", "Personal/b.txt"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::{collection_href_with_base, decode_and_validate_path};

    #[test]
    fn collection_alias_survives_subpath_and_member_requests() {
        let id = "7c1341b2-e785-42b9-b2bd-919d87a539c2";
        for protocol in ["caldav", "carddav"] {
            for suffix in ["", "/", "/object.ics", "/object.vcf"] {
                assert_eq!(
                    collection_href_with_base(
                        "/cloud",
                        protocol,
                        &format!("/{protocol}/{id}{suffix}"),
                        id
                    ),
                    format!("/cloud/{protocol}/{id}/")
                );
                assert_eq!(
                    collection_href_with_base(
                        "/cloud",
                        protocol,
                        &format!("/cloud/{protocol}/admin/{id}{suffix}"),
                        id
                    ),
                    format!("/cloud/{protocol}/admin/{id}/")
                );
            }
        }
    }

    #[test]
    fn request_path_encoding_is_preserved() {
        let id = "7c1341b2-e785-42b9-b2bd-919d87a539c2";
        assert_eq!(
            collection_href_with_base(
                "",
                "caldav",
                &format!("/caldav/user%40example.com/{id}/event.ics"),
                id
            ),
            format!("/caldav/user%40example.com/{id}/")
        );
    }

    // ── Issue #315: WebDAV percent-decoding security tests ──
    // Regression pin: a%2Fb must NOT silently become a nested path a/b.
    // Paths containing / are NOT allowed in storage (path_service::validate_storage_name).

    #[test]
    fn plain_path_unchanged() {
        assert_eq!(decode_and_validate_path("simple").unwrap(), "simple");
        assert_eq!(
            decode_and_validate_path("folder/file.txt").unwrap(),
            "folder/file.txt"
        );
    }

    #[test]
    fn space_and_unicode_decoded() {
        assert_eq!(
            decode_and_validate_path("hello%20world").unwrap(),
            "hello world"
        );
        assert_eq!(
            decode_and_validate_path("caf%C3%A9").unwrap(), // UTF-8 for é
            "café"
        );
    }

    #[test]
    fn percent_2f_uppercase_rejected() {
        // %2F is the uppercase encoding of /
        assert!(decode_and_validate_path("a%2Fb").is_err());
    }

    #[test]
    fn percent_2f_lowercase_rejected() {
        // %2f is the lowercase encoding of / — both must be rejected
        assert!(decode_and_validate_path("a%2fb").is_err());
    }

    #[test]
    fn percent_5c_uppercase_rejected() {
        // %5C is the uppercase encoding of \
        assert!(decode_and_validate_path("a%5Cb").is_err());
    }

    #[test]
    fn percent_5c_lowercase_rejected() {
        // %5c is the lowercase encoding of \
        assert!(decode_and_validate_path("a%5cb").is_err());
    }

    #[test]
    fn real_slash_still_splits() {
        // A real slash in the input is preserved (it's not encoded)
        assert_eq!(
            decode_and_validate_path("folder/file").unwrap(),
            "folder/file"
        );
    }

    #[test]
    fn destination_header_with_percent_2f_rejected() {
        // Simulate a Destination header like /webdav/folder/a%2Fb (should become a/b on decode, fail)
        assert!(decode_and_validate_path("folder/a%2Fb").is_err());
    }

    #[test]
    fn traversal_still_rejected_by_caller() {
        // . and .. are handled by the caller (reject_path_traversal), not here
        // but the helper itself doesn't decode them specially
        assert_eq!(decode_and_validate_path("..").unwrap(), "..");
        assert_eq!(decode_and_validate_path(".").unwrap(), ".");
    }
}

#[cfg(test)]
mod collection_id_tests {
    //! MKCALENDAR / CardDAV MKCOL created the collection under a fresh server
    //! UUID, so it was unreachable at its Request-URI: a PUT into a new address
    //! book got 400 and a retried MKCALENDAR made a second calendar. These pin
    //! the mapping that makes the create and every later request agree.
    use super::*;

    const ALICE: Uuid = Uuid::from_u128(0xa11ce);
    const BOB: Uuid = Uuid::from_u128(0xb0b);

    #[test]
    fn client_uuid_is_used_verbatim() {
        let id = "6f1c2e8a-2b4d-4c3e-9a1b-0d2e3f4a5b6c";
        assert_eq!(
            collection_id_for_create("caldav", ALICE, id).to_string(),
            id
        );
    }

    #[test]
    fn named_segment_maps_to_same_id_on_create_and_lookup() {
        let created = collection_id_for_create("carddav", ALICE, "work");
        assert_eq!(
            resolve_collection_path("carddav", ALICE, "alice/work/x.vcf"),
            format!("alice/{created}/x.vcf")
        );
        assert_eq!(
            resolve_collection_path("carddav", ALICE, "alice/work"),
            format!("alice/{created}")
        );
    }

    #[test]
    fn derived_id_is_scoped_to_owner_and_protocol() {
        let a = collection_id_for_create("caldav", ALICE, "work");
        assert_ne!(a, collection_id_for_create("caldav", BOB, "work"));
        assert_ne!(a, collection_id_for_create("carddav", ALICE, "work"));
        assert_eq!(a.get_version_num(), 8);
    }

    // Bob must not be able to create at alice's derived id: the 405 would
    // tell him alice has a calendar called "work".
    #[test]
    fn create_rederives_a_v8_segment() {
        let alices = collection_id_for_create("caldav", ALICE, "work").to_string();
        assert_ne!(
            collection_id_for_create("caldav", BOB, &alices).to_string(),
            alices
        );
        // ...while a lookup by that id (the href PROPFIND lists) still works.
        let path = format!("alice/{alices}/x.ics");
        assert_eq!(resolve_collection_path("caldav", ALICE, &path), path);
    }

    #[test]
    fn uuid_paths_home_and_principals_are_untouched() {
        let id = "6f1c2e8a-2b4d-4c3e-9a1b-0d2e3f4a5b6c";
        for p in [
            "",
            "alice",
            "alice/",
            "principals/alice",
            &format!("{id}/x.ics"),
            &format!("alice/{id}/x.ics"),
        ] {
            assert_eq!(resolve_collection_path("caldav", ALICE, p), p);
        }
    }

    #[test]
    fn create_segment_targets() {
        let id = "6f1c2e8a-2b4d-4c3e-9a1b-0d2e3f4a5b6c";
        let seg = |p| collection_create_segment(p, "alice").ok();
        assert_eq!(seg("alice/work"), Some("work"));
        assert_eq!(seg("alice/work/"), Some("work"));
        assert_eq!(seg("work/"), Some("work"));
        assert_eq!(seg(id), Some(id));
        let status = |p| {
            collection_create_segment(p, "alice")
                .unwrap_err()
                .status_code
        };
        assert_eq!(status(""), axum::http::StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(status("alice"), axum::http::StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(status("alice/a/b"), axum::http::StatusCode::CONFLICT);
        assert_eq!(
            status("principals/alice"),
            axum::http::StatusCode::FORBIDDEN
        );
    }
}
