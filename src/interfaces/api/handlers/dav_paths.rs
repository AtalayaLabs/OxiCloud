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

/// A DAV collection (calendar, address book) is created AT its Request-URI
/// (RFC 4918 §9.3, RFC 4791 §5.3.1) and must answer there afterwards. Its last
/// path segment is stored as `dav_uri` (owner-scoped, unique): a UUID-shaped
/// segment (DAVx5, Apple) is also the collection's id, any other one (`work`,
/// Evolution's uids) is looked up through `(owner_id, dav_uri)`.
///
/// `dav_uri` is kept percent-encoded, as it appears in a URI, so the owner's
/// listing can emit it as the href verbatim. Handlers see decoded paths;
/// this is the one encoding both the create and the lookup go through.
pub(crate) fn dav_uri_of(segment: &str) -> String {
    super::webdav_handler::encode_uri_path(segment)
}

/// A create whose collection exists answers 405, not the 409 `AlreadyExists`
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

/// Split `{username}/{collection}[/{member}]` when `collection` is a name
/// rather than a UUID, i.e. when it has to be looked up by `dav_uri`. Paths
/// whose first segment is already a collection UUID, the bare home and
/// `principals/...` yield `None`.
fn split_named_collection(path: &str) -> Option<(&str, &str, Option<&str>)> {
    let mut parts = path.splitn(3, '/');
    let (first, collection) = (parts.next()?, parts.next()?);
    let named = first != "principals"
        && !collection.is_empty()
        && Uuid::parse_str(first).is_err()
        && Uuid::parse_str(collection).is_err();
    named.then(|| (first, collection, parts.next()))
}

/// Rewrite a named collection segment to the id `lookup` finds for its
/// `dav_uri`, so the handlers, which address collections by id, reach the
/// collection the client created. One indexed query, and only for named
/// paths; an unknown name is left as is for the handler to refuse.
///
/// Names are per owner and `lookup` searches the caller's own, so a named
/// path under another user's home (`/caldav/alice/work/` sent by Bob) is
/// refused with 404 rather than resolved: it would reach Bob's `work`, and a
/// PUT or DELETE meant for Alice's calendar would land in his. 404, not 403,
/// so the answer does not say whether Alice has such a collection. A shared
/// collection is reached by its UUID, which needs no lookup.
pub(crate) async fn resolve_named_collection<F, Fut>(
    path: String,
    username: &str,
    lookup: F,
) -> Result<String, crate::interfaces::errors::AppError>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Result<Option<Uuid>, crate::domain::errors::DomainError>>,
{
    let Some((first, collection, member)) = split_named_collection(&path) else {
        return Ok(path);
    };
    if first != username {
        tracing::info!(
            target: "audit",
            event = "dav.collection_path_rejected",
            reason = "foreign_home",
            home = %first,
            username = %username,
            "named collection under another user's home refused",
        );
        return Err(crate::interfaces::errors::AppError::not_found(
            "No such collection",
        ));
    }
    let Some(id) = lookup(dav_uri_of(collection)).await? else {
        return Ok(path);
    };
    Ok(match member {
        Some(member) => format!("{first}/{id}/{member}"),
        None => format!("{first}/{id}"),
    })
}

/// The segment a collection create targets: `{collection}` or
/// `{username}/{collection}`. The caller's own home (`""`, `{username}`)
/// already exists → 405; collections do not nest → 409; another user's
/// home → 403, since the collection would be created in the caller's home
/// while the response claims the requested URI.
///
/// A bare `{collection}` targets the same collection as
/// `{username}/{collection}`.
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
        [home, collection] if !collection.is_empty() && *home == username => Ok(collection),
        [_, collection] if !collection.is_empty() => Err(AppError::forbidden(
            "Collections can only be created in your own home",
        )),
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
mod collection_uri_tests {
    //! MKCALENDAR / CardDAV MKCOL created the collection under a fresh server
    //! UUID, so it was unreachable at its Request-URI: a PUT into a new address
    //! book got 400 and a retried MKCALENDAR made a second calendar. These pin
    //! the path handling that makes the create and every later request agree.
    use super::*;

    const ID: &str = "6f1c2e8a-2b4d-4c3e-9a1b-0d2e3f4a5b6c";

    #[test]
    fn named_collection_is_split_for_lookup() {
        assert_eq!(
            split_named_collection("alice/work/x.ics"),
            Some(("alice", "work", Some("x.ics")))
        );
        assert_eq!(
            split_named_collection("alice/work"),
            Some(("alice", "work", None))
        );
    }

    #[test]
    fn uuid_paths_home_and_principals_need_no_lookup() {
        for p in [
            "",
            "alice",
            "alice/",
            "principals/alice",
            &format!("{ID}/x.ics"),
            &format!("alice/{ID}/x.ics"),
            &format!("alice/{}/x.ics", ID.to_uppercase()),
        ] {
            assert_eq!(split_named_collection(p), None, "{p}");
        }
    }

    #[tokio::test]
    async fn resolved_name_is_rewritten_to_the_id() {
        let id = Uuid::parse_str(ID).unwrap();
        let got = resolve_named_collection("alice/work/x.ics".into(), "alice", |uri| async move {
            assert_eq!(uri, "work");
            Ok(Some(id))
        })
        .await
        .unwrap();
        assert_eq!(got, format!("alice/{ID}/x.ics"));
        // Unknown name: left for the handler to refuse.
        let got = resolve_named_collection("alice/nope".into(), "alice", |_| async { Ok(None) })
            .await
            .unwrap();
        assert_eq!(got, "alice/nope");
    }

    // Regression (review of #987): the username segment of a named path was
    // ignored and the name looked up among the CALLER's collections, so Bob
    // sending `PUT /caldav/alice/work/x.ics` wrote into his own `work`.
    #[tokio::test]
    async fn a_name_under_another_users_home_is_not_resolved() {
        let err = resolve_named_collection("alice/work/x.ics".into(), "bob", |_| async {
            panic!("must not look the name up among the caller's collections")
        })
        .await
        .unwrap_err();
        assert_eq!(err.status_code, axum::http::StatusCode::NOT_FOUND);
        // A UUID path under another home needs no lookup: shared
        // collections are reached that way, and authz decides.
        let shared = format!("alice/{ID}/x.ics");
        let got = resolve_named_collection(shared.clone(), "bob", |_| async {
            panic!("no lookup for a UUID")
        })
        .await
        .unwrap();
        assert_eq!(got, shared);
    }

    // The create stores and the lookup queries the same encoding, so a
    // non-ASCII name resolves, and the listing can emit it as an href.
    #[test]
    fn dav_uri_is_the_percent_encoded_segment() {
        assert_eq!(dav_uri_of("work"), "work");
        assert_eq!(dav_uri_of("Büro Team"), "B%C3%BCro%20Team");
        assert_eq!(dav_uri_of(&ID.to_uppercase()), ID.to_uppercase());
    }

    #[test]
    fn create_segment_targets() {
        let seg = |p| collection_create_segment(p, "alice").ok();
        assert_eq!(seg("alice/work"), Some("work"));
        assert_eq!(seg("alice/work/"), Some("work"));
        assert_eq!(seg("work/"), Some("work"));
        assert_eq!(seg(ID), Some(ID));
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
        // Regression (review of #987): `MKCALENDAR /caldav/bob/x/` sent by
        // Alice answered 201 and created `x` in Alice's home.
        assert_eq!(status("bob/x"), axum::http::StatusCode::FORBIDDEN);
        assert_eq!(
            status(&format!("bob/{ID}")),
            axum::http::StatusCode::FORBIDDEN
        );
    }
}
