# Offline tests for `drive-audio-to-notion.star`. Drive metadata and Notion fixtures mirror the real response shapes;
# the download+transcribe subprocess follows the step's exit-code contract (0 transcript, 63 too large, 75 retry, 65 rejected).
#   starness test catalog/research/drive-audio-to-notion_test.star

load("drive-audio-to-notion.star", "S", "chart")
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

FILE_ID = "1Zx9QeYv4kTn2bWcR8sLmPaHd7uF3gJ0o"
DS_ID = "1f3c9c2e-5d8a-4b6f-9e1d-2c3b4a5f6e7d"
CTX = {"file_id": FILE_ID, "data_source_id": DS_ID}
TRANSCRIPT = "Okay, let's start. We agreed to ship the beta on Friday and Priya will draft the release notes."
PAGE = {"object": "page", "id": "59833787-2cf9-4fdf-8782-e53db20768a5",
        "url": "https://www.notion.so/Beta-ship-plan-598337872cf94fdf8782e53db20768a5"}

def drive(ext = "mp3", mime = "audio/mpeg", size = "482113", status = 200):
    meta = {"kind": "drive#file", "id": FILE_ID, "name": "standup-2026-12-04." + ext, "mimeType": mime, "size": size, "fileExtension": ext}
    if status != 200:
        meta = {"error": {"code": status, "message": "File not found: %s." % FILE_ID}}
    return stub_http(S.inspecting, status = status, json = meta)

def transcribe(text = TRANSCRIPT, exit_code = 0, stderr = ""):
    return stub_cmd(S.transcribing, exit_code = exit_code, stdout = text if exit_code == 0 else "", stderr = stderr)

def query(results = [], status = 200):
    return stub_http(S.finding_page, status = status, json = {"object": "list", "results": results, "has_more": False})

def create(status = 200):
    body = PAGE if status == 200 else {"object": "error", "status": status, "code": "validation_error" if status == 400 else "service_unavailable",
                                       "message": "Drive File ID is not a property that exists." if status == 400 else "Notion is unavailable."}
    return stub_http(S.creating_page, status = status, json = body)

def transcribe_cmd(call):
    script = call.cmd[2]
    return (call.cmd[:2] == ["sh", "-c"] and "alt=media" in script and "--max-filesize 26214400" in script and
            "trap 'rm -rf" in script and "response_format=text" in script and
            call.env_keys == ["EXT", "FILE_ID", "GOOGLE_DRIVE_ACCESS_TOKEN", "MODEL", "OPENAI_API_KEY"])

def created_page(call):
    kids = call.json["children"]
    return (call.url == "https://api.notion.com/v1/pages" and call.headers["Notion-Version"] == "2025-09-03" and
            call.json["parent"] == {"type": "data_source_id", "data_source_id": DS_ID} and
            call.json["properties"]["Drive File ID"]["rich_text"][0]["text"]["content"] == FILE_ID and
            call.json["properties"]["Name"]["title"][0]["text"]["content"] == "Beta ship plan" and
            [k["type"] for k in kids] == ["heading_2", "paragraph", "bulleted_list_item", "bulleted_list_item", "heading_2", "paragraph"] and
            kids[-1]["paragraph"]["rich_text"][0]["text"]["content"] == TRANSCRIPT)

def failed_with(reason, not_visited = []):
    return [assert_terminal(S.failed), assert_not_visited(not_visited),
            assert_context_where(lambda ctx: ctx.reason.startswith(reason), label = "reason " + reason)]

tests = suite(
    machine = chart,
    stubs = [
        drive(),
        transcribe(),
        stub_llm(S.summarizing, output = {"title": "Beta ship plan", "summary": "The team set a Friday beta date.",
                                          "key_points": ["Beta ships Friday", "Priya drafts release notes"]}),
        query(),
        create(),
    ],
    scenarios = [
        scenario(
            name = "new_audio_is_transcribed_summarized_and_saved",
            context = CTX,
            expect = [
                assert_terminal(S.done),
                assert_context(page_id = PAGE["id"], url = PAGE["url"], reused = False, transcript = TRANSCRIPT, audio_ext = "mp3", error = ""),
                assert_invoked(S.inspecting, times = 1, check = lambda call: call.url.startswith("https://www.googleapis.com/drive/v3/files/" + FILE_ID + "?")),
                assert_invoked(S.transcribing, times = 1, check = transcribe_cmd),
                assert_invoked(S.summarizing, check = lambda call: TRANSCRIPT in call.prompt),
                assert_invoked(S.finding_page, check = lambda call: call.url == "https://api.notion.com/v1/data_sources/%s/query" % DS_ID and
                               call.json["filter"] == {"property": "Drive File ID", "rich_text": {"equals": FILE_ID}}),
                assert_invoked(S.creating_page, times = 1, check = created_page),
            ],
        ),
        scenario(
            name = "file_not_readable_yet_backs_off_and_retries",
            context = CTX,
            stubs = [stub_sequence(S.inspecting, [drive(status = 404), drive(status = 503), drive()]),
                     stub_sequence(S.transcribing, [transcribe(exit_code = 75, stderr = "drive download: curl 0, HTTP 403"), transcribe()])],
            steps = [assert_state(S.backing_off), advance_time("1999ms"), assert_state(S.backing_off), advance_time("1ms"),
                     assert_state(S.backing_off), advance_time("4s"), assert_state(S.backing_off), advance_time("2s")],
            expect = [assert_terminal(S.done), assert_invoked(S.inspecting, times = 3), assert_invoked(S.transcribing, times = 2)],
        ),
        scenario(
            name = "notion_outage_retries_write_and_adopts_committed_page",
            context = CTX,
            stubs = [
                stub_sequence(S.finding_page, [query(status = 503), query(), query(results = [PAGE])]),
                stub_http(S.creating_page, error = "operation timed out"),
            ],
            steps = [advance_time("2s"), advance_time("4s")],
            expect = [
                assert_terminal(S.done),
                assert_context(page_id = PAGE["id"], reused = True),
                assert_invoked(S.transcribing, times = 1),
                assert_invoked(S.summarizing, times = 1),
                assert_invoked(S.finding_page, times = 3),
                assert_invoked(S.creating_page, times = 1),
            ],
        ),
        scenario(
            name = "existing_page_is_reused_without_creating",
            context = CTX,
            stubs = [query(results = [PAGE])],
            expect = [assert_terminal(S.done), assert_context(page_id = PAGE["id"], reused = True), assert_not_visited([S.creating_page])],
        ),
        scenario(
            name = "repeated_create_failures_exhaust_the_write_budget",
            context = dict(CTX, max_attempts = 2),
            stubs = [create(status = 503)],
            steps = [advance_time("2s"), advance_time("4s")],
            expect = failed_with("retries_exhausted:write") + [assert_invoked(S.finding_page, times = 2), assert_invoked(S.creating_page, times = 2)],
        ),
        scenario(
            name = "notion_schema_rejection_fails_without_retry",
            context = CTX,
            stubs = [create(status = 400)],
            expect = failed_with("notion_http_400: Drive File ID is not a property", [S.backing_off]),
        ),
        scenario(
            name = "silent_audio_fails_without_summary",
            context = CTX,
            stubs = [transcribe(text = "  \n")],
            expect = failed_with("empty_transcript", [S.summarizing, S.creating_page]) + [assert_context(stage = "transcribe")],
        ),
        scenario(
            name = "unsupported_audio_fails_before_download",
            context = CTX,
            stubs = [drive(ext = "pdf", mime = "application/pdf")],
            expect = failed_with("unsupported_format: pdf (application/pdf)", [S.transcribing, S.backing_off]),
        ),
        scenario(
            name = "oversized_audio_fails_from_metadata_before_download",
            context = CTX,
            stubs = [drive(size = "30000000")],
            expect = failed_with("file_too_large", [S.transcribing]),
        ),
        scenario(
            name = "download_over_cap_fails_with_curl_exit_63",
            context = CTX,
            stubs = [transcribe(exit_code = 63)],
            expect = failed_with("file_too_large", [S.summarizing, S.backing_off]),
        ),
        scenario(
            name = "transcription_outage_exhausts_retry_budget",
            context = dict(CTX, max_attempts = 2),
            stubs = [transcribe(exit_code = 75, stderr = '{"error": {"message": "The server had an error."}}')],
            steps = [advance_time("2s"), advance_time("4s")],
            expect = failed_with("retries_exhausted:transcribe", [S.summarizing]) + [assert_invoked(S.transcribing, times = 2)],
        ),
        scenario(
            name = "cancel_while_backing_off_stops_the_run",
            context = CTX,
            stubs = [drive(status = 503)],
            steps = [assert_state(S.backing_off), send_event("CANCEL")],
            expect = failed_with("cancelled", [S.transcribing]) + [assert_invoked(S.inspecting, times = 1)],
        ),
        scenario(
            name = "invalid_ids_fail_before_any_io",
            context = {"file_id": FILE_ID, "data_source_id": "../pages"},
            expect = failed_with("invalid_input", [S.processing]),
        ),
    ],
)
