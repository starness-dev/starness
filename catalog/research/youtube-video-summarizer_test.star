# Offline tests for `youtube-video-summarizer.star`. The metadata fixture mirrors a YouTube Data API v3 videos.list
# response (snippet + contentDetails); captions mirror yt-dlp's json3 output (window-style events without segs,
# multi-seg lines, and "\n" append events). LLM calls are stubbed.
#   starness test catalog/research/youtube-video-summarizer_test.star

load("youtube-video-summarizer.star", "S", "chart")
load(
    "@starness/test",
    "advance_time",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "stub_cmd",
    "stub_http",
    "stub_llm",
    "stub_sequence",
    "suite",
)

ID = "dQw4w9WgXcQ"
META = {"kind": "youtube#videoListResponse", "items": [{
    "kind": "youtube#video",
    "id": ID,
    "snippet": {"publishedAt": "2009-10-25T06:57:33Z", "title": "Rick Astley - Never Gonna Give You Up (Official Video)",
                "description": "The official video for Never Gonna Give You Up by Rick Astley.", "channelTitle": "Rick Astley"},
    "contentDetails": {"duration": "PT3M33S", "definition": "hd", "caption": "true"},
}], "pageInfo": {"totalResults": 1, "resultsPerPage": 1}}
CAPTIONS = json.encode({"wireMagic": "pb3", "events": [
    {"tStartMs": 0, "dDurationMs": 213000, "id": 1, "wWinId": 1},
    {"tStartMs": 18800, "dDurationMs": 4000, "wWinId": 1, "segs": [{"utf8": "We're no"}, {"utf8": " strangers to love", "tOffsetMs": 400}]},
    {"tStartMs": 22800, "dDurationMs": 10, "wWinId": 1, "aAppend": 1, "segs": [{"utf8": "\n"}]},
    {"tStartMs": 43000, "dDurationMs": 3500, "wWinId": 1, "segs": [{"utf8": "Never gonna give you up"}]},
]})
LINE1 = "[0:18] We're no strangers to love"
ANALYSIS = {
    "summary": "A love song promising unwavering commitment.",
    "key_takeaways": ["The narrator pledges loyalty."],
    "highlights": [
        {"timestamp": "0:43", "seconds": 43, "title": "Chorus", "summary": "The famous refrain begins."},
        {"timestamp": "0:18", "seconds": 18, "title": "Opening", "summary": "Verse one opens."},
        {"timestamp": "9:59", "seconds": 599, "title": "Invented", "summary": "Past the end of the captions."},
    ],
    "open_questions": ["Who is the song addressed to?"],
}
QUOTA_403 = {"error": {"code": 403, "message": "The request cannot be completed because you have exceeded your quota.",
                       "errors": [{"message": "The request cannot be completed because you have exceeded your quota.",
                                   "domain": "youtube.quota", "reason": "quotaExceeded"}]}}
UNAVAILABLE_503 = {"error": {"code": 503, "message": "The service is currently unavailable.",
                             "errors": [{"domain": "global", "reason": "backendError"}]}}
NO_LLM = assert_not_visited([S.analyzing])

def failed(kind, fragment):
    return [assert_terminal(S.failed), assert_context(error_kind = kind), NO_LLM,
            assert_context_where(lambda ctx: fragment in ctx.error, label = "actionable error contains %r" % fragment)]

def highlights(expected):
    return assert_context_where(lambda ctx: [h.timestamp for h in ctx.analysis.highlights] == expected,
                                label = "highlights == %r" % expected)

def fetch_call_ok(call):
    if hasattr(call, "url"):  # metadata: key only in the header, never in the traced URL
        return call.url.endswith("&id=" + ID) and "key=" not in call.url and call.headers["X-goog-api-key"] == "<secret:YOUTUBE_API_KEY>"
    # captions: yt-dlp's own output must never reach stdout, which carries only the json3 payload
    return call.cmd[:2] == ["sh", "-c"] and '>"$d/log" 2>&1' in call.cmd[2] and call.env_keys == ["VIDEO_ID"]

# Exhausting 3 retries takes exactly 1s + 2s + 4s of backoff; each attempt invokes both fetch items.
EXHAUST_RETRIES = [advance_time("1s"), advance_time("2s"), advance_time("3999ms"), assert_state(S.backing_off), advance_time("1ms")]

tests = suite(
    machine = chart,
    stubs = [
        stub_http("metadata", status = 200, json = META),
        stub_cmd("captions", stdout = CAPTIONS),
        stub_llm(S.analyzing, output = ANALYSIS),
    ],
    scenarios = [
        scenario(
            name = "captioned_video_produces_timestamped_highlights",
            context = {"video_id": ID},
            expect = [
                assert_terminal(S.done),
                assert_context(channel = "Rick Astley", duration = "PT3M33S", attempt = 0, last_caption_s = 43,
                               transcript = LINE1 + "\n[0:43] Never gonna give you up"),
                highlights(["0:18", "0:43"]),
                assert_invoked(S.fetching, times = 2, check = fetch_call_ok),
                assert_invoked(S.analyzing, times = 1),
            ],
        ),
        scenario(
            name = "transcript_cap_drops_later_lines_and_highlights",
            context = {"video_id": ID, "max_transcript_chars": len(LINE1) + 1},
            expect = [assert_terminal(S.done), assert_context(transcript = LINE1, last_caption_s = 18), highlights(["0:18"])],
        ),
        scenario(
            name = "url_instead_of_id_rejected_without_fetching",
            context = {"video_id": "https://www.youtube.com/watch?v=" + ID},
            expect = failed("invalid_video_id", "11-character") + [assert_not_visited([S.fetching])],
        ),
        scenario(
            name = "empty_items_is_unavailable_video",
            context = {"video_id": "AAAAAAAAAAA"},
            stubs = [stub_http("metadata", status = 200, json = {"kind": "youtube#videoListResponse", "items": [],
                                                               "pageInfo": {"totalResults": 0, "resultsPerPage": 0}})],
            expect = failed("video_unavailable", "private, deleted, or does not exist"),
        ),
        scenario(
            name = "quota_403_reports_reason_without_retrying",
            context = {"video_id": ID},
            stubs = [stub_http("metadata", status = 403, json = QUOTA_403)],
            expect = failed("api_error", "403 quotaExceeded") + [
                assert_context_where(lambda ctx: "YOUTUBE_API_KEY" in ctx.error, label = "credentials/quota hint"),
                assert_not_visited([S.backing_off]),
            ],
        ),
        scenario(
            name = "missing_captions_fail_before_llm",
            context = {"video_id": ID},
            stubs = [stub_cmd("captions", exit_code = 66, stderr = "no English captions for " + ID)],
            expect = failed("no_captions", "enable captions"),
        ),
        scenario(
            name = "empty_caption_track_fails_before_llm",
            context = {"video_id": ID},
            stubs = [stub_cmd("captions", stdout = json.encode({"wireMagic": "pb3", "events": [{"tStartMs": 0, "segs": [{"utf8": "\n"}]}]}))],
            expect = failed("no_captions", "caption track is empty"),
        ),
        scenario(
            name = "malformed_caption_payload_fails_before_llm",
            context = {"video_id": ID},
            stubs = [stub_cmd("captions", stdout = "[youtube] " + ID + ": Downloading webpage\n" + CAPTIONS[:40])],
            expect = failed("fetch_failed", "unrecognized caption payload"),
        ),
        scenario(
            name = "transient_503_retries_then_succeeds",
            context = {"video_id": ID},
            stubs = [stub_sequence("metadata", [stub_http("metadata", status = 503, json = UNAVAILABLE_503),
                                                stub_http("metadata", status = 200, json = META)])],
            steps = [advance_time("999ms"), assert_state(S.backing_off), advance_time("1ms")],
            expect = [assert_terminal(S.done), assert_context(attempt = 1, error = ""), assert_invoked(S.fetching, times = 4)],
        ),
        scenario(
            name = "persistent_503_exhausts_retries",
            context = {"video_id": ID},
            stubs = [stub_http("metadata", status = 503, json = UNAVAILABLE_503)],
            steps = EXHAUST_RETRIES,
            expect = failed("api_error", "503 backendError") + [assert_context(attempt = 3), assert_invoked(S.fetching, times = 8)],
        ),
        scenario(
            name = "caption_timeout_exhausts_retries",
            context = {"video_id": ID},
            stubs = [stub_cmd("captions", error = "command timed out after 120000ms")],
            steps = EXHAUST_RETRIES,
            expect = failed("fetch_failed", "timed out") + [assert_context(attempt = 3), assert_invoked(S.fetching, times = 8),
                                                           assert_visited([S.backing_off])],
        ),
        scenario(
            name = "llm_error_is_captured",
            context = {"video_id": ID},
            stubs = [stub_llm(S.analyzing, error = "provider 500")],
            expect = [assert_terminal(S.failed), assert_context(error_kind = "llm_failed"),
                      assert_context_where(lambda ctx: "provider 500" in ctx.error, label = "llm error captured")],
        ),
    ],
)
