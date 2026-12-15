+++
title = "Web UI and Static Frontend Security Policy"
paths = [
    "static/",
]
symbols = [
    "escapeHtml",
    "mr_url",
    "maybeInitAnalytics",
    "fetchNewSessionToken",
]
+++

## Link Schemes and Untrusted Data Rendering

- HTML escaping (`escapeHtml`) prevents tag/attribute breakout but does **not**
  block `javascript:` or `data:` URLs in `href` or `src` attributes. Every
  external URL rendered into an anchor `href` (such as `data.mr_url` or
  reference links) must explicitly validate an `https://` or `http://` scheme
  before interpolation.
- Never render raw untrusted markdown, HTML, commit text, or API fields with
  `innerHTML` without explicit escaping.

## Third-Party Scripts, Analytics, and Auth Isolation

- Third-party analytics must remain strictly opt-in via server configuration
  (`server.analytics_id`) so self-hosted deployments never contact external
  analytics endpoints by default, and must never load on `/auth/verify` or
  while any authentication token parameter is present in the URL.
- Any external script tag must set `referrerpolicy="no-referrer"` and stay
  compatible with the server's `Content-Security-Policy`.
