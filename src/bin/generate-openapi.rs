use oxicloud::common::config::AppConfig;
use oxicloud::common::di::{AppServiceFactory, Bootstrap};
use oxicloud::common::spec_tag::require_release_tag_or_exit;
use oxicloud::infrastructure::db::DbPools;
use oxicloud::interfaces::api::{ApiDoc, mark_policies};
use sqlx::postgres::PgPoolOptions;
use std::fs;
use std::path::PathBuf;
use utoipa::OpenApi;

/// Writes `resources/gen/openapi.json`.
///
/// # Why this builds the whole service graph
///
/// The per-operation security markers are DERIVED from the compiled policy
/// table, not from a list kept alongside it — so the published spec and the
/// enforced gate are one thing rather than two that agree. The table is
/// produced by `create_api_routes`, because policies are declared at their
/// routes (`policy_get(h).policy([...])`), and a `Router` cannot be asked
/// what it holds.
///
/// So this needs an `AppState` VALUE. It does NOT need a database:
///
/// * `DbPools` holds two `PgPool`s, and `connect_lazy` builds one without
///   contacting a server.
/// * `build_app_state` issues exactly two queries while constructing —
///   `load_ops_banners` and `load_migration_readonly` — and both tolerate
///   failure by design, logging a warning and returning a default. That is
///   what makes a dead pool survivable here.
/// * Nothing in `di.rs` WRITES to the filesystem during construction. It
///   does READ one thing — the locale directory, which `with_config`
///   turns into a registry and panics without — so that path is anchored
///   on `CARGO_MANIFEST_DIR` rather than the config default.
///
/// It spawns a few background tickers that die with the process, and logs
/// those two warnings. Nothing persists, and no real instance is touched.
#[tokio::main]
async fn main() {
    // `info.version` carries OXICLOUD_TAG (see the utoipa `info()` in
    // src/interfaces/api/mod.rs). Refuse to write a spec stamped with a
    // bare commit SHA — it would pass locally and fail CI's drift job for
    // everyone. See src/common/spec_tag.rs.
    require_release_tag_or_exit("generate-openapi", env!("OXICLOUD_TAG"));

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut openapi = ApiDoc::openapi();

    // A pool that CANNOT connect — port 1, where nothing listens.
    //
    // Deliberately not the configured URL. This said "a pool that never
    // connects" and pointed at `AppConfig::default()`, which on a
    // developer's machine is a RUNNING local Postgres: the one fatal
    // construction-time read succeeded here and timed out in CI, so the
    // claim was verified on a machine that disproved it. An unconnectable
    // URL makes the generator fail the same way everywhere, which is the
    // only way that claim stays true.
    let lazy = |url: &str| {
        PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect_lazy(url)
            .expect("a parseable connection string")
    };
    // EVERY feature on, deliberately.
    //
    // The policy markers come from the built router, and
    // `create_api_routes` branches on feature flags — so a feature that is
    // off in `AppConfig::default()` has no router here, hence no
    // declarations, hence default markers for operations the server would
    // in fact gate differently. Four are off by default: faces, external
    // mounts, NextCloud and WOPI.
    //
    // The operation LIST is unaffected (it comes from the `#[utoipa::path]`
    // macros at compile time), which is what makes this easy to miss: the
    // spec looks complete while a marker quietly reads as the default.
    //
    // Today nothing drifts — those features' routes resolve through PREFIX
    // declarations like the `/admin` nest, which exist whether or not the
    // routes were built, and turning them all on changes 0 of 250
    // operations. Pinning them on keeps it that way, so the published spec
    // describes what the BUILD can serve rather than what one config
    // enables.
    //
    // `all_enabled()` rather than a list of flags here: it is an
    // exhaustive literal, so a feature added later fails to COMPILE until
    // it is listed, where a list here would just silently miss it. WOPI
    // lives in its own config section, so it is set separately.
    let mut config = AppConfig::default();
    config.features = oxicloud::common::config::FeaturesConfig::all_enabled();
    config.wopi.enabled = true;
    let url = "postgres://spec-only@127.0.0.1:1/oxicloud_spec_only";
    let pools = DbPools {
        primary: lazy(url),
        maintenance: lazy(url),
    };

    // The locales path IS read — `with_config` builds the locale registry
    // from it and panics if the directory is missing. Anchored on
    // `CARGO_MANIFEST_DIR` so `just openapi` works from any cwd. The
    // storage path is never touched: no request is served here.
    let factory = AppServiceFactory::with_config(
        config.storage_path.clone(),
        manifest_dir.join("frontend").join("static").join("locales"),
        config.clone(),
    );
    let state = factory
        .build_app_state(Some(pools), Bootstrap::SpecOnly)
        .await
        .expect("service graph builds without a database");
    // The SAME function the server installs its registry from, so the
    // spec cannot be marked from a different table than the gate
    // enforces. Nothing here is decorated with middleware, which is sound
    // because a layer cannot change a declaration.
    let registry = oxicloud::interfaces::api::routes::app_policies(&state.into());

    // Spec generation validates the declarations: `security(...)` is
    // derived from the policy, so an annotation that disagrees is stale or
    // a declaration is missing. Reported, not fatal, while the two are
    // being reconciled.
    // Step 4 of PR 2: an operation nobody classified on the scope axis.
    // Reported over the REST operations in the spec PLUS the DAV pairs,
    // which are in no spec at all — see `undefined_scopes`.
    let unclassified = oxicloud::interfaces::api::undefined_scopes(
        &openapi,
        &registry,
        &oxicloud::interfaces::api::policy_declarations::dav_ops(),
    );
    if !unclassified.is_empty() {
        eprintln!(
            "\n{} operation(s) declare no scope (ScopeReq::Undefined):\n",
            unclassified.len()
        );
        for op in &unclassified {
            eprintln!("  {op}");
        }
        eprintln!(
            "\nDeclare an area with `scope_by_verb(..)`, or state \
             `scopeless()` deliberately.\n"
        );
        std::process::exit(1);
    }

    // Step 4 of PR 2: a declaration that cannot COMPILE is reported here,
    // not swallowed. `mark_policies` skips such an operation, which made a
    // broken declaration look identical to a missing one in the spec.
    let broken = oxicloud::interfaces::api::compile_failures(&openapi, &registry);
    if !broken.is_empty() {
        eprintln!(
            "\n{} operation(s) have declarations that do not compile:\n",
            broken.len()
        );
        for (method, path, why) in &broken {
            eprintln!("  {method} {path}\n      {why}");
        }
        eprintln!();
        std::process::exit(1);
    }

    let findings = oxicloud::interfaces::api::audit_declared_security(&openapi, &registry);
    if findings.is_empty() {
        println!("auth declarations: macro and policy agree on every operation");
    } else {
        println!(
            "auth declarations: {} operation(s) where the macro and the policy disagree",
            findings.len()
        );
        for (method, path, macro_says, policy_says) in &findings {
            println!("  {method:7} {path:52} macro={macro_says:8} policy={policy_says}");
        }
    }

    mark_policies(&mut openapi, &registry);

    // An EMPTY schema — `{}`, no type, no `$ref`, no `oneOf` — tells a
    // consumer nothing whatever. `body = serde_json::Value` in a utoipa
    // declaration produces exactly that, and four endpoints had it.
    //
    // A nullable-`$ref` union (`oneOf: [null, $ref]`) is NOT this and is
    // fine: it names the type. Ed drew that line, and it is the right one —
    // `object` is weak but honest, where an empty schema is silence
    // pretending to be a contract.
    //
    // Budget ZERO, deliberately: unlike the unions, there is no legitimate
    // reason to add one, and `Object` is always available when a body really
    // is ad-hoc JSON.
    // A nullable-`$ref` union (`oneOf: [null, $ref]`) NAMES its type, so it is
    // allowed — unlike an empty schema. But it is weaker for a generated
    // client than a direct `$ref`, so the count may not GROW: a new response
    // field uses omit-when-absent instead. See
    // `docs/architecture/api-contract.md`.
    //
    // A ceiling rather than a ban, because converting an existing one is a
    // breaking change per field, and 27 breaks for tidiness is a worse trade
    // than one break for a feature. Lower this when a conversion rides along
    // with a change that was happening anyway.
    let unions = count_nullable_ref_unions(&openapi);
    if unions > NULLABLE_REF_UNION_CEILING {
        eprintln!(
            "\n{unions} nullable-$ref unions, ceiling is {NULLABLE_REF_UNION_CEILING}.\n\n  \
             A new `Option<SomeDto>` RESPONSE field emits `oneOf: [null, $ref]`, \
             which a\n  generated client must narrow. Omit the field when absent \
             and name the\n  type instead:\n\n    \
             #[serde(skip_serializing_if = \"Option::is_none\")]\n    \
             #[schema(value_type = SomeDto)]\n    pub field: Option<SomeDto>,\n\n  \
             On a REQUEST field the union is correct — a client may send null — \
             so raise\n  the ceiling and say so. Same if null carries meaning \
             the absence does not.\n"
        );
        std::process::exit(1);
    }
    println!("nullable-$ref unions: {unions} (ceiling {NULLABLE_REF_UNION_CEILING})");

    let untyped = untyped_schema_positions(&openapi);
    if !untyped.is_empty() {
        eprintln!(
            "\n{} schema position(s) carry NO type information:\n",
            untyped.len()
        );
        for position in &untyped {
            eprintln!("  {position}");
        }
        eprintln!(
            "\n  An empty schema is `any` to every consumer. If the payload is \
             genuinely\n  ad-hoc JSON, declare `Object` — weak, but it says \
             `object`. Never\n  `serde_json::Value`, which emits `{{}}`.\n"
        );
        std::process::exit(1);
    }
    println!("schema positions with no type: 0");

    let json =
        serde_json::to_string_pretty(&openapi).expect("Failed to serialize OpenAPI spec to JSON");

    let resources_gen_dir = manifest_dir.join("resources").join("gen");
    fs::create_dir_all(&resources_gen_dir).expect("Failed to create resources/gen directory");

    let output_path = resources_gen_dir.join("openapi.json");
    fs::write(&output_path, json).expect("Failed to write OpenAPI spec to file");

    println!("OpenAPI spec written to {}", output_path.display());
}

/// Is this media type JSON, and therefore owed a schema?
///
/// Binary and form payloads are NOT: for `application/octet-stream`,
/// `application/zip`, `image/webp` or `multipart/form-data`, OpenAPI 3.1
/// treats an absent schema as the correct encoding rather than an omission,
/// and demanding one would produce fifteen false alarms — which is what the
/// first version of this gate did.
fn is_json(media: &str) -> bool {
    media == "application/json" || media.ends_with("+json")
}

/// Schema positions that carry no shape information at all.
///
/// Walks only places that genuinely hold a schema — a component, a
/// property, `items`, a composition branch, a request body, a response
/// body — so a `properties` MAP (whose keys are field names) is never
/// mistaken for a schema, which a naive key-based walk does.
fn untyped_schema_positions(spec: &utoipa::openapi::OpenApi) -> Vec<String> {
    const SHAPE: [&str; 10] = [
        "type",
        "$ref",
        "oneOf",
        "anyOf",
        "allOf",
        "properties",
        "items",
        "enum",
        "const",
        "additionalProperties",
    ];

    fn visit(schema: &serde_json::Value, path: &str, out: &mut Vec<String>) {
        let Some(map) = schema.as_object() else {
            return;
        };
        if !SHAPE.iter().any(|k| map.contains_key(*k)) {
            out.push(path.to_string());
            return;
        }
        if let Some(props) = map.get("properties").and_then(|p| p.as_object()) {
            for (name, sub) in props {
                visit(sub, &format!("{path}.{name}"), out);
            }
        }
        for key in ["items", "additionalProperties", "not"] {
            if let Some(sub) = map.get(key).filter(|v| v.is_object()) {
                visit(sub, &format!("{path}.{key}"), out);
            }
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            if let Some(branches) = map.get(key).and_then(|v| v.as_array()) {
                for (i, sub) in branches.iter().enumerate() {
                    visit(sub, &format!("{path}.{key}[{i}]"), out);
                }
            }
        }
    }

    let doc = serde_json::to_value(spec).expect("the spec serialises");
    let mut out = Vec::new();

    if let Some(schemas) = doc
        .get("components")
        .and_then(|c| c.get("schemas"))
        .and_then(|s| s.as_object())
    {
        for (name, schema) in schemas {
            visit(schema, &format!("schema {name}"), &mut out);
        }
    }

    if let Some(paths) = doc.get("paths").and_then(|p| p.as_object()) {
        for (path, item) in paths {
            let Some(methods) = item.as_object() else {
                continue;
            };
            for (method, op) in methods {
                // Request body.
                if let Some(content) = op
                    .get("requestBody")
                    .and_then(|b| b.get("content"))
                    .and_then(|c| c.as_object())
                {
                    for (media, body) in content {
                        if !is_json(media) {
                            continue;
                        }
                        match body.get("schema") {
                            Some(schema) => visit(
                                schema,
                                &format!("{method} {path} request {media}"),
                                &mut out,
                            ),
                            // No `schema` key at all is the same silence.
                            None => {
                                out.push(format!("{method} {path} request {media} (no schema)"))
                            }
                        }
                    }
                }
                // Responses.
                if let Some(responses) = op.get("responses").and_then(|r| r.as_object()) {
                    for (status, response) in responses {
                        let Some(content) = response.get("content").and_then(|c| c.as_object())
                        else {
                            continue;
                        };
                        for (media, body) in content {
                            if !is_json(media) {
                                continue;
                            }
                            match body.get("schema") {
                                Some(schema) => visit(
                                    schema,
                                    &format!("{method} {path} {status} {media}"),
                                    &mut out,
                                ),
                                None => out
                                    .push(format!("{method} {path} {status} {media} (no schema)")),
                            }
                        }
                    }
                }
            }
        }
    }

    out
}

/// Today's count, which may fall but not rise.
///
/// 27 when the rule was written: 18 distinct component fields plus inline
/// duplicates of the same schemas in path responses.
const NULLABLE_REF_UNION_CEILING: usize = 27;

/// Counts `oneOf`/`anyOf` lists that mix `type: null` with a `$ref`.
fn count_nullable_ref_unions(spec: &utoipa::openapi::OpenApi) -> usize {
    fn walk(node: &serde_json::Value, found: &mut usize) {
        match node {
            serde_json::Value::Object(map) => {
                for key in ["oneOf", "anyOf"] {
                    if let Some(serde_json::Value::Array(variants)) = map.get(key) {
                        let has_null = variants
                            .iter()
                            .any(|v| v.get("type").and_then(|t| t.as_str()) == Some("null"));
                        let has_ref = variants.iter().any(|v| v.get("$ref").is_some());
                        if has_null && has_ref {
                            *found += 1;
                        }
                    }
                }
                for value in map.values() {
                    walk(value, found);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, found);
                }
            }
            _ => {}
        }
    }

    let doc = serde_json::to_value(spec).expect("the spec serialises");
    let mut found = 0;
    walk(&doc, &mut found);
    found
}
