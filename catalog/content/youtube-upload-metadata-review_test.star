# Offline tests for `youtube-upload-metadata-review.star`. YouTube, the clock and the LLM are stubs: these scenarios
# verify field preservation in the PUT body, reviewer edits, future-time checks before every write, retries, and cancel.
#   starness test catalog/content/youtube-upload-metadata-review_test.star

load("youtube-upload-metadata-review.star", "ReviewEvent", "S", "chart")
load(
    "@starness/test",
    "advance_time",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_state",
    "assert_terminal",
    "scenario",
    "send_event",
    "stub_cmd",
    "stub_http",
    "stub_llm",
    "stub_sequence",
    "suite",
)

CTX = {"video_id": "vid1"}
NOW = "2026-12-05T12:00:00Z"
WHEN = "2026-12-08T15:00:00Z"

# Non-default writable values that videos.update would reset if omitted, plus read-only fields that must not be sent.
SNIPPET = {
    "title": "raw upload", "description": "Unedited.", "channelId": "UCxyz", "categoryId": "28",
    "defaultLanguage": "en", "defaultAudioLanguage": "es",
}
STATUS = {
    "privacyStatus": "private", "uploadStatus": "processed", "embeddable": False, "license": "creativeCommon",
    "publicStatsViewable": False, "selfDeclaredMadeForKids": False, "containsSyntheticMedia": True,
}

def video(**status):
    st = dict(STATUS)
    st.update(status)
    return stub_http(S.loading_video, status = 200, json = {"items": [{"id": "vid1", "snippet": SNIPPET, "status": st}]})

def clock(now = NOW):
    return stub_cmd(exit_code = 0, stdout = now + "\n")

DRAFT = {"title": "Build a Rust CLI in 10 Minutes", "description": "Step-by-step Rust CLI tutorial.", "tags": ["rust", " cli ", ""]}
APPROVE = {"title": DRAFT["title"], "description": DRAFT["description"], "tags_text": "rust, cli", "publish_at": WHEN}
OK = stub_http(status = 200, json = {"id": "vid1"})
UNAVAILABLE = stub_http(status = 503, json = {"error": {"message": "Backend Error"}})

def put_body(call, title, description, tags, publish_at = WHEN):
    return call.method == "PUT" and call.json == {
        "id": "vid1",
        "snippet": {"title": title, "description": description, "tags": tags, "categoryId": "28", "defaultLanguage": "en", "defaultAudioLanguage": "es"},
        "status": {
            "privacyStatus": "private", "publishAt": publish_at, "embeddable": False, "license": "creativeCommon",
            "publicStatsViewable": False, "selfDeclaredMadeForKids": False, "containsSyntheticMedia": True,
        },
    }

def proposed(call):
    return put_body(call, DRAFT["title"], DRAFT["description"], ["rust", "cli"])

tests = suite(
    machine = chart,
    stubs = [
        video(),
        stub_llm(S.drafting, output = DRAFT),
        stub_sequence(S.checking_clock, items = [clock()], repeat_last = True),
        stub_sequence(S.updating, items = [OK], repeat_last = True),
    ],
    scenarios = [
        scenario(
            name = "approve_as_proposed_preserves_existing_fields",
            context = CTX,
            steps = [
                assert_state(S.awaiting_review),
                send_event(ReviewEvent.APPROVE, {"publish_at": "tomorrow 3pm"}),
                send_event(ReviewEvent.APPROVE, {"publish_at": "2026-12-08T15:00:00+01:00"}),
                send_event(ReviewEvent.APPROVE, {"publish_at": "2026-12-08 15:00:00Z"}),
                assert_state(S.awaiting_review),  # malformed times never reach the clock or the API
                send_event(ReviewEvent.APPROVE, APPROVE),
            ],
            expect = [
                assert_terminal(S.scheduled),
                assert_invoked(S.loading_video, check = lambda call: call.method == "GET" and call.url.endswith("&id=vid1")),
                assert_invoked(S.drafting, check = lambda call: "raw upload" in call.prompt),
                assert_invoked(S.checking_clock, times = 1),
                assert_invoked(S.updating, times = 1, check = proposed),
                assert_context(publish_at = WHEN, error = ""),
            ],
        ),
        scenario(
            name = "reviewer_edits_reach_put_body",
            context = CTX,
            steps = [send_event(ReviewEvent.APPROVE, {"title": "  My Edited Title ", "description": "Edited.", "tags_text": "a, b,,c", "publish_at": WHEN})],
            expect = [
                assert_terminal(S.scheduled),
                assert_invoked(S.updating, times = 1, check = lambda call: put_body(call, "My Edited Title", "Edited.", ["a", "b", "c"])),
            ],
        ),
        scenario(
            name = "past_publish_time_returns_to_review",
            stubs = [stub_sequence(S.checking_clock, items = [clock("2026-12-09T00:00:00Z"), clock()])],
            steps = [
                send_event(ReviewEvent.APPROVE, APPROVE),
                assert_state(S.awaiting_review),
                send_event(ReviewEvent.APPROVE, dict(APPROVE, publish_at = "2026-12-10T09:30:00Z")),
            ],
            expect = [
                assert_terminal(S.scheduled),
                assert_invoked(S.updating, times = 1, check = lambda call: call.json["status"]["publishAt"] == "2026-12-10T09:30:00Z"),
                assert_context(error = ""),
            ],
        ),
        scenario(
            name = "transient_503_rechecks_clock_and_retries_identical_put",
            context = CTX,
            stubs = [stub_sequence(S.updating, items = [UNAVAILABLE, OK])],
            steps = [
                send_event(ReviewEvent.APPROVE, APPROVE),
                assert_state(S.retry_wait),
                advance_time("1999ms"),
                assert_state(S.retry_wait),
                advance_time("1ms"),
            ],
            expect = [
                assert_terminal(S.scheduled),
                assert_invoked(S.checking_clock, times = 2),
                assert_invoked(S.updating, times = 2, check = proposed),
                assert_context(attempt = 1, error = ""),
            ],
        ),
        scenario(
            name = "publish_time_passing_during_retry_blocks_write",
            stubs = [
                stub_sequence(S.updating, items = [UNAVAILABLE]),
                stub_sequence(S.checking_clock, items = [clock(), clock("2026-12-08T15:00:00Z")]),
            ],
            steps = [
                send_event(ReviewEvent.APPROVE, APPROVE),
                advance_time("2s"),
                assert_state(S.awaiting_review),
                send_event(ReviewEvent.CANCEL),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.updating, times = 1),
                assert_context(error = "Cancelled"),
            ],
        ),
        scenario(
            name = "retries_exhausted_on_network_errors",
            context = dict(CTX, max_attempts = 2),
            stubs = [stub_sequence(S.updating, items = [stub_http(error = "connection reset")], repeat_last = True)],
            steps = [send_event(ReviewEvent.APPROVE, APPROVE), advance_time("2s")],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.updating, times = 2),
                assert_context(attempt = 1), assert_context_where(lambda ctx: "connection reset" in ctx.error, label = "transport error captured"),
            ],
        ),
        scenario(
            name = "client_error_fails_without_retry",
            stubs = [stub_sequence(S.updating, items = [stub_http(status = 400, json = {"error": {"message": "Invalid publishAt"}})])],
            steps = [send_event(ReviewEvent.APPROVE, APPROVE)],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.retry_wait]),
                assert_context(error = "YouTube API HTTP 400: Invalid publishAt"),
            ],
        ),
        scenario(
            name = "cancel_during_retry_wait_sends_no_more_puts",
            stubs = [stub_sequence(S.updating, items = [UNAVAILABLE])],
            steps = [send_event(ReviewEvent.APPROVE, APPROVE), assert_state(S.retry_wait), send_event(ReviewEvent.CANCEL), advance_time("1m")],
            expect = [assert_terminal(S.failed), assert_invoked(S.updating, times = 1), assert_context(error = "Cancelled")],
        ),
        scenario(
            name = "already_scheduled_video_is_skipped",
            stubs = [video(publishAt = WHEN)],
            expect = [assert_terminal(S.skipped), assert_not_visited([S.drafting]), assert_context(reason = "not_private_or_already_scheduled")],
        ),
        scenario(
            name = "public_video_is_never_made_private",
            stubs = [video(privacyStatus = "public")],
            expect = [assert_terminal(S.skipped), assert_not_visited([S.drafting, S.updating])],
        ),
        scenario(
            name = "reject_skips_without_update",
            steps = [send_event(ReviewEvent.REJECT)],
            expect = [assert_terminal(S.skipped), assert_not_visited([S.checking_clock, S.updating]), assert_context(reason = "rejected")],
        ),
        scenario(
            name = "missing_video_fails",
            context = CTX,
            stubs = [stub_http(S.loading_video, status = 200, json = {"items": []})],
            expect = [assert_terminal(S.failed), assert_not_visited([S.drafting]), assert_context(error = "Video not found: vid1")],
        ),
        scenario(
            name = "llm_error_fails",
            stubs = [stub_llm(S.drafting, error = "rate limited")],
            expect = [assert_terminal(S.failed), assert_not_visited([S.awaiting_review]), assert_context_where(lambda ctx: "rate limited" in ctx.error, label = "LLM error captured")],
        ),
    ],
)
