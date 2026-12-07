# GitLab merge request review: protocol findings

The target project owns the merge request (MR), its discussion, and a Git ref
for its submitted head. Use the target throughout. A webhook, an API snapshot,
and a Git fetch can each observe a different revision. Joining them by MR
number alone can produce a valid-looking review of the wrong code.

## Current Sashiko behavior

At `2cb60f79`, the [webhook route](../src/server.rs) selects the provider and
verifies the raw body before ingestion. Without a configured secret it requires
the local token or explicit unsafe-submit mode. The [GitLab parser](../src/forge.rs)
returns `object_kind` as the action, accepts every MR hook, reads the actor as
author, and substitutes head for missing base. The route builds `base..head`,
so a native open can yield an empty range. At delivery the
[reviewer](../src/reviewer.rs) derives the slug from the display URL and tests
whether that URL contains `gitlab`. The [forge worker](../src/worker/forge.rs)
polls and gathers feedback through GitHub APIs and permanently fails non-GitHub
outbox rows. These are separate failure points: fixing webhook parsing cannot
by itself enable delivery.

## Contracts and corrections

**Authentication.** Say *authenticated project webhook*: the legacy
`X-Gitlab-Token` is a shared token, not a signature. The event header is
`X-Gitlab-Event: Merge Request Hook`. Signing tokens were introduced behind a
default-on flag in 19.0 and became generally available in 19.1. The modern
signature covers `webhook-id.webhook-timestamp.<raw body>` with HMAC-SHA256;
strip `whsec_`, decode the base64 key, and compare against the space-separated
`v1,<base64>` entries. ID and timestamp alone do not indicate signing. Both
schemes can be configured upstream with *different* secrets. Prefer a present
signature and reject an incomplete or invalid signed delivery rather than
downgrading it. GitLab recommends checking timestamp freshness. Sashiko
currently has one inbound secret, compares signatures but not time, and falls
back to the legacy path if a signature triplet is incomplete. Distinguish
support for either configuration from support for simultaneous key migration.
Sources: [headers and signing][hooks], [event schema][events],
[Sashiko verification](../src/forge.rs).

**Eligibility and identity.** Require the MR kind; dispatch on
`object_attributes.action`. Review `open` (including drafts) and `reopen`.
For `update`, `oldrev` signals a code update, not the range base; test for a
changed head or `changes.draft = {previous: true, current: false}`. The
current `draft: false` alone cannot distinguish ready from a title edit.
Updates may have empty `changes`; approval, unapproval, close and merge are
separate actions. The top-level `user` is the actor, `author_id` the author.
Use the target MR API's `author.username` for the existing username exclusion,
not the pusher or Git commit author. `project` is the target; check its ID
against `target_project_id`. `source_project_id` can differ, and the builder
permits absent source data and `last_commit`. Use `object_attributes.iid`
within the target, not the globally scoped `id`. With no event head, a later
GET cannot prove which head triggered the event: handle current-head discovery
as reconciliation, not as verified historical attribution. Sources:
[MR events][events], [hook builder][builder], [MR API][mrs], [REST IDs][rest].

**Addressing and credentials.** Start from the configured HTTPS installation
root, including port and *all* prefix components. Append `/api/v4`; do not
resolve that leading slash against the host root. Encode `group/sub/project`
once as one project identifier (`group%2Fsub%2Fproject`); the prefix is not
part of the namespace. GitLab also accepts the numeric target project ID.
Prefer retaining it even when posting by encoded path: a path can move or be
reused. Revalidate identity before delivering stale work. Scope every request,
redirect, pagination link and Git credential lookup to the intended installation;
host-only checks do not isolate sibling installations. A moved-project
redirect is not permission to send a token or review text elsewhere.
Sources: [relative installations][prefix], [REST encoding, redirects and
pagination][rest], [Notes API][notes].

For conventional access tokens, `PRIVATE-TOKEN` is an API header; `read_api`
covers reads, `api` covers writing a note subject to the principal's actual
permissions. `read_repository` covers private Git pulls, not general MR API
reads; `write_repository` is not a substitute for API write access. For a
personal access token, `api` also covers Git-over-HTTP; the scope table does
not extend that guarantee to project/group tokens. Configure repository read
scope when needed. For a personal token over HTTPS use a nonempty username
and the token as password; do not assume API-header authentication works for
Git. Keep webhook, GitLab API/Git, and GitHub credentials separate by purpose
and destination. Sources: [REST authentication][auth], [token scopes][scopes],
[Git over HTTPS][pat].

**Resolve and fetch.** `GET /projects/:id/merge_requests/:iid` returns the
*latest* `diff_refs`, initially empty while prepared asynchronously.
`GET .../:iid/versions` describes stored versions: `base_commit_sha` is
the merge base, `start_commit_sha` is the target tip at version creation,
and `head_commit_sha` is the source head. Use base-to-head from one version,
not start-to-head, webhook `oldrev`, merge-result SHA, or today's target tip.
Match the event head, using stored versions if the latest differs. Head alone
cannot disambiguate two versions with the same head and different bases;
define whether deduplication deliberately treats those as one review. An
absent or ambiguous match is not permission to invent a range. Sources:
[single MR, diff versions and SHA definitions][mrs], [native hook fields][builder].

Fetch `refs/merge-requests/:iid/head` from the **target** repository. GitLab
documents this for private forks too. Compare the fetched object ID to the
resolved head and ensure the merge base is locally available before producing
patches. The moving ref does not guarantee historical objects remain fetchable;
it is deleted 14 days after close or merge. Persist the fetched revision when
needed. Posting a finished review needs no fresh checkout, surviving source
branch or reopened MR. Sources: [checkout and ref lifetime][checkout],
[diff versions][mrs], [note creation][notes].

**Polling.** List project MRs with `state=opened`, `scope=all`,
`order_by=updated_at`, explicit `sort`, and an inclusive `updated_after`;
`updated_before` is inclusive too. The default order is creation time.
Follow trusted `Link: rel="next"` where supplied; do not require totals or
assume one page (`per_page` defaults to 20, maximum 100). Keep timestamp
precision and replay boundary ties. Checkpoint per instance and target only
after every page and eligible item is durably accounted for. The API documents
paging, not a snapshot of a mutable list: a bounded time window plus overlap
reduces races but cannot prove completeness with offset pagination. Periodic
full open-set reconciliation covers still-open omissions. An MR opened and
closed between polls is outside an open-only recovery guarantee. Sources:
[project MR filters][mrs], [pagination][rest],
[existing polling and checkpoint behavior](../src/worker/forge.rs).

**Feedback.** Use paginated `GET .../:iid/discussions` for individual notes,
threads and inline notes. GitLab explicitly excludes `DiscussionNote` items
from the Notes API; combining endpoints requires deduplication by note ID.
Flatten each thread's `notes[]`, preserving each note's own author ID,
username, body and timestamp, not the resolver or thread starter. Skip
`system` notes. Resolve the posting account via `GET /user` and compare
instance-scoped IDs, not body markers or display names. That identifies the
bot only if it uses a dedicated account; account rotation needs an explicit
historical identity policy. Diff positions can identify head, paths and
lines; unpositioned notes need not refer to any known revision. Do not assign
them the current head from their timestamp. Do not expose internal notes or
their replies through a public summary. Page failure means incomplete
feedback, even when preceding pages were empty after filtering. Sources:
[discussion types and fields][discussions], [pagination implementation][pages],
[current user][user], [internal notes][locks].

**Publication and retries.** `POST .../:iid/notes` with `body` creates a
top-level note (limit 1,000,000 characters). Identify the reviewed head in the
text. `merge_request_diff_head_sha` is for the `/merge` quick action, not an
ordinary note revision binding. The [route][route] and [helper][helper]
authorize `create_note`; they do not require an open MR. The [MR policy][policy]
requires visibility; a [discussion lock][issuable] prevents nonmembers from
posting, not all users. Closure and merge are therefore not delivery failures
by themselves. They are also not promises of success after permission loss,
project archival or deletion. No authenticated instance was tested; do not
promise a specific denial status for all such cases. See [note parameters][notes]
and [discussion lock semantics][locks].

Distinguish a definitive rejection from a transient failure: honor
`Retry-After` on 429, bound retries for service errors, diagnose credential,
visibility and validation failures. The [current worker](../src/worker/forge.rs)
classifies failures by GitHub error strings. Inbound `webhook-id` is stable
across retries and equals `Idempotency-Key` (the latter introduced in 17.4);
manual resend reuses the key. Neither key unifies webhook and polling
discoveries. Deduplicate by bound target, IID and chosen revision identity.
The [Notes POST][notes] documents no idempotency key. A timeout after remote
creation, or a crash before the local sent transition, can duplicate a note;
a unique [local outbox row](../src/migrations/010_forge_outbox.sql) cannot
eliminate this gap. Sources: [webhook delivery headers and resend][hooks],
[REST failure responses][errors].

## Acceptance fixtures

| Fixture | Decisive assertion |
| --- | --- |
| Legacy token; 19.0 timestamp and ID without signature; signed body with multiple signatures; tampered, incomplete and stale signatures | Accept the configured valid scheme; a present invalid signature cannot fall back to token auth. |
| Draft open, reopen, push with empty `changes`, ready transition, ordinary title edit, approvals, close and merge; actor and author on opposite sides of bot exclusion | Only eligible revisions queue. Missing head or author information is not silently replaced with actor or latest historical identity. |
| Divergent target tip, old head, source head and merge base; empty latest refs, then force-push during fetch; private fork and deleted source | Extract actual expected patches from the verified target MR ref or defer; no empty range, synthetic merge or foreign clone credentials. |
| Nested prefix, nondefault port, nested namespace, target ID distinct from IID and MR ID; moved/reused path, malicious next link and redirects | Exact encoded API path; no credentials or summary sent to a different project or installation. |
| Two pages tied at a fractional timestamp; second page fails; page contents move; concurrent webhook for the same head | No checkpoint past an unfinished scan; replay plus reconciliation queues the still-open head once. |
| Individual note, two-author inline thread, bot summary and human quotation, system and internal notes; failure on last page | Human authorship and available position survive, private text stays private, incomplete differs from empty. |
| Merge or close before completion and before send; locked discussion with member and nonmember; 429 then 201; response lost after create | Permitted note posts on original target with reviewed SHA; sent row stays sent. Permission rejection, delayed retry and ambiguous delivery are distinguishable. |

[hooks]: https://docs.gitlab.com/user/project/integrations/webhooks/
[events]: https://docs.gitlab.com/user/project/integrations/webhook_events/#merge-request-events
[builder]: https://gitlab.com/gitlab-org/gitlab/-/blob/d7b9a6176ab4e279465ba3ee09922cde2b74de47/lib/gitlab/hook_data/merge_request_builder.rb
[mrs]: https://docs.gitlab.com/api/merge_requests/
[rest]: https://docs.gitlab.com/api/rest/
[prefix]: https://docs.gitlab.com/install/relative_url/
[auth]: https://docs.gitlab.com/api/rest/authentication/
[scopes]: https://docs.gitlab.com/security/tokens/access_token_scopes/
[pat]: https://docs.gitlab.com/user/profile/personal_access_tokens/#use-git-over-https
[checkout]: https://docs.gitlab.com/user/project/merge_requests/merge_request_troubleshooting/#check-out-merge-requests-locally-through-the-head-ref
[notes]: https://docs.gitlab.com/api/notes/#create-a-merge-request-note
[discussions]: https://docs.gitlab.com/api/discussions/#list-all-merge-request-discussion-items
[pages]: https://gitlab.com/gitlab-org/gitlab/-/blob/d7b9a6176ab4e279465ba3ee09922cde2b74de47/lib/api/discussions.rb#L57-65
[user]: https://docs.gitlab.com/api/users/#retrieve-the-current-user
[locks]: https://docs.gitlab.com/user/discussions/
[route]: https://gitlab.com/gitlab-org/gitlab/-/blob/d7b9a6176ab4e279465ba3ee09922cde2b74de47/lib/api/notes.rb#L147-171
[helper]: https://gitlab.com/gitlab-org/gitlab/-/blob/d7b9a6176ab4e279465ba3ee09922cde2b74de47/lib/api/helpers/notes_helpers.rb#L158-165
[policy]: https://gitlab.com/gitlab-org/gitlab/-/blob/d7b9a6176ab4e279465ba3ee09922cde2b74de47/app/policies/merge_request_policy.rb
[issuable]: https://gitlab.com/gitlab-org/gitlab/-/blob/d7b9a6176ab4e279465ba3ee09922cde2b74de47/app/policies/issuable_policy.rb
[errors]: https://docs.gitlab.com/api/rest/troubleshooting/#status-codes
