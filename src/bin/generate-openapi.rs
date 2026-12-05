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

    // A field typed `Option<SomeRef>` is emitted as `oneOf: [null, $ref]`,
    // which OpenAPI 3.1 reads correctly and a diff tool can only describe as
    // `any` — so a consumer is told nothing about the shape. The remedy,
    // where the wire allows it, is to omit the field when absent and declare
    // the type directly (`skip_serializing_if` + `schema(value_type = …)`),
    // which is what the five address fields do.
    //
    // This gate FREEZES the existing count rather than demanding the sweep:
    // converting the rest means deciding per field whether null stays on the
    // wire, and that is a breaking change each time. New ones, though, are
    // cheap to avoid at the moment of writing — which is the only moment
    // anyone has the context to decide.
    let unions = count_nullable_ref_unions(&openapi);
    if unions > NULLABLE_REF_UNION_BUDGET {
        eprintln!(
            "\n{unions} nullable-$ref unions in the spec, budget is \
             {NULLABLE_REF_UNION_BUDGET}.\n\n  \
             A new `Option<SomeDto>` field emits `oneOf: [null, $ref]`, which \
             a consumer reads as untyped.\n  Prefer omitting the field when \
             absent and naming the type directly:\n\n    \
             #[serde(skip_serializing_if = \"Option::is_none\")]\n    \
             #[schema(value_type = SomeDto)]\n    pub field: Option<SomeDto>,\n\n  \
             If null genuinely has to stay on the wire, raise \
             NULLABLE_REF_UNION_BUDGET in src/bin/generate-openapi.rs and say \
             why.\n"
        );
        std::process::exit(1);
    }
    println!("nullable-$ref unions: {unions} (budget {NULLABLE_REF_UNION_BUDGET})");

    let json =
        serde_json::to_string_pretty(&openapi).expect("Failed to serialize OpenAPI spec to JSON");

    let resources_gen_dir = manifest_dir.join("resources").join("gen");
    fs::create_dir_all(&resources_gen_dir).expect("Failed to create resources/gen directory");

    let output_path = resources_gen_dir.join("openapi.json");
    fs::write(&output_path, json).expect("Failed to write OpenAPI spec to file");

    println!("OpenAPI spec written to {}", output_path.display());
}

/// What the spec is allowed to carry today, not a target.
///
/// Lower it when a union is removed; raising it needs a reason in the
/// commit message. 27 at the time of writing, every one of them a field
/// typed `Option<SomeRef>` that predates the gate.
const NULLABLE_REF_UNION_BUDGET: usize = 27;

/// Counts `oneOf`/`anyOf` lists that mix `type: null` with a `$ref`.
///
/// Walks the whole document rather than just `components`, because an
/// inline response schema can carry the same shape.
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

    let as_json = serde_json::to_value(spec).expect("the spec serialises");
    let mut found = 0;
    walk(&as_json, &mut found);
    found
}
