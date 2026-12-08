# API contract — everything is typed

A rule and the gate that holds it: **every JSON payload the API publishes
declares its shape.** The purpose is the generated client, not tidiness —
`frontend/src/lib/api/generated/openapi/` is derived from the spec, so an
untyped field in `resources/gen/openapi.json` is an untyped field in every
consumer's SDK. The more the spec says, the less a client guesses.

## Three tiers, and only the third is banned

| what the spec says | verdict |
|---|---|
| a `$ref` to a named DTO | **what to aim for** — the SDK gets a type with fields |
| `type: object` (via `body = Object`) | acceptable when the payload is genuinely ad-hoc JSON |
| `{}` — an empty schema | **banned**, and the generator refuses to write it |

An empty schema is not a weak contract, it is the absence of one dressed as
a contract: a consumer reads it as `any` and learns nothing, including
whether a request body is required at all.

**The usual cause is `serde_json::Value` in a `#[utoipa::path]`.** It emits
`{}`. Four endpoints had it — `people/recluster`, `oidc/link/start`,
`drive-policies/defaults/{kind}` and `settings/registration` — plus
`files/{id}/rename`, which declared a `content_type` with no schema at all
for a body that has always been exactly `{ "name": … }`. Use `Object` when
the payload really is ad-hoc; declare a DTO when it is not, as that one now
does with `RenameFileDto`.

## Nullable fields: prefer the type, a union is acceptable

`Option<SomeDto>` is emitted as `oneOf: [{type: null}, {$ref}]`. That is
correct OpenAPI 3.1 and it NAMES the type, so it is allowed — a diff tool
describes it as `any`, but a client can still narrow it.

Better, where the wire permits: omit the field when absent and declare the
type directly, which is what the five address fields do.

```rust
#[serde(skip_serializing_if = "Option::is_none")]
#[schema(value_type = IpGeoLocDto)]
pub last_seen_ip: Option<IpGeoLocDto>,
```

The spec then carries a plain `$ref` and the TS SDK says `IpGeoLocDto`
rather than `null | IpGeoLocDto`.

**The rule, concretely:**

1. **A new RESPONSE field uses the direct form.** The ceiling in
   `generate-openapi.rs` enforces it: today's 27 are allowed, 28 fails.
2. **Do not sweep the existing 27.** Each conversion changes the wire from
   `null` to absent, so it is a breaking change per field — 27 breaks for
   tidiness is a worse trade than one break for a feature.
3. **Convert opportunistically.** When a DTO is already changing for another
   reason, convert its union in the same commit: the break rides an existing
   break and costs a client nothing extra. That is how the five address
   fields were done.
4. **A REQUEST field keeps its union.** `AdminCreateUserDto.role` is the
   case: serde accepts an explicit `null` from a client, so the union is
   ACCURATE, and `skip_serializing_if` is meaningless on a field we
   deserialise. Lower the ceiling past this one and the spec would start
   lying.

**The best candidates, when their time comes**, are the eight that mean
"this facet does not apply" — `JobSummary.paused_run`, `.startup`,
`.scheduled_via`, `HeaderPayload.migration` / `.rotation` / `.holder`. For
those, `null` and absent carry identical meaning, so a conversion loses
nothing semantically. The remaining ten are optional nested objects and
enums where the same is usually but not always true.

The 27 are 18 distinct component fields plus inline duplicates of the same
schemas in path responses, which is why the count exceeds the field list.

## Binary bodies are exempt, and must be

`application/octet-stream`, `application/zip`, `image/webp` and
`multipart/form-data` carry no schema by design — OpenAPI 3.1 treats its
absence as the correct encoding. The gate checks `application/json` and
`*+json` only; the first version of it did not, and reported fifteen false
alarms.

## The gate

`src/bin/generate-openapi.rs` walks every real schema position — a
component, a property, `items`, a composition branch, a request body, a
response body — and **exits non-zero** if any JSON one carries no shape
keyword. Budget is zero: unlike the nullable unions there is no legitimate
reason to add one, and `Object` is always available.

It walks positions rather than matching keys, so a `properties` MAP (whose
keys are field names) is never mistaken for a schema. A key-based walk
reports eight `CursorListResponse_*` false positives.

Related gates, all in the same generator or `just` recipes:

- `just check-openapi-gen` — is the committed spec reproducible?
- `just check-openapi-breaking` — what does this branch change for clients?
- `just check-openapi-lint` — is the spec semantically valid (Redocly)?

## Not covered yet

**71 payloads are `type: object`** — `DriveDto.policies`,
`NotificationDto.payload`, and some sixty job endpoints. Each is honest and
each is weak. Typing them is the next rung by this rule's own logic, and a
second budget could freeze the count meanwhile.
