# =============================================================
# OxiCloud – `wopi_view_first` discovery via /api/config
# =============================================================
# The SPA opens office documents read-only only when
# `features.wopi_view_first === true`; a dropped field reads as
# `undefined` and silently restores edit-first, so pin it.
# =============================================================

GET {{base_url}}/api/config

HTTP 200
[Asserts]
jsonpath "$.features.wopi_view_first" exists
jsonpath "$.features.wopi_view_first" isBoolean
# Default off: opening a document goes straight into editing, as before the flag.
jsonpath "$.features.wopi_view_first" == false
