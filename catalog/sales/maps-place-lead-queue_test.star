# Offline tests for `maps-place-lead-queue.star`. Sheets and Places responses are hand-written stubs trimmed to the
# fields the workflow reads (values:batchGet valueRanges, searchText `places`, Google API error bodies).
#   starness test catalog/sales/maps-place-lead-queue_test.star

load("maps-place-lead-queue.star", "S", "chart")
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
    "stub_http",
    "stub_sequence",
    "suite",
)

SHEET_ID = "1qLeadsQueueSheet"
SHEETS = "https://sheets.googleapis.com/v4/spreadsheets/" + SHEET_ID
DATE = "Sat, 05 Dec 2026 09:00:00 GMT"
QUEUE = [
    ["plumbers", "Austin, TX", ""],
    ["dentists", "Denver, CO", "pending"],
    ["roofers", "Tampa, FL", "retry"],
    ["bakeries", "Boise, ID", "done", "2026-12-01T09:00:00Z"],  # already processed
    ["electricians", ""],  # incomplete row
]

def queue(rows = QUEUE, known = [["ChIJknownRoofer"]]):
    return stub_http(S.load_queue, headers = {"date": DATE}, json = {"valueRanges": [
        {"range": "Queue!A2:D6", "values": rows}, {"range": "Results!A2:A2", "values": known}]})

def place(pid, name):
    return {"id": pid, "displayName": {"text": name, "languageCode": "en"}, "formattedAddress": name + " St",
            "nationalPhoneNumber": "(512) 555-0100", "websiteUri": "https://" + pid.lower() + ".biz", "rating": 4.6,
            "userRatingCount": 120, "googleMapsUri": "https://maps.google.com/?cid=" + pid}

def places(target, *ps):
    return stub_http(target, json = {"places": list(ps)})

def api_error(target, code, status, message):
    return stub_http(target, status = code, json = {"error": {"code": code, "message": message, "status": status}})

QUOTA = lambda target: api_error(target, 429, "RESOURCE_EXHAUSTED", "Quota exceeded for quota metric 'SearchTextRequest'.")
UNAVAILABLE = lambda target: api_error(target, 503, "UNAVAILABLE", "The service is currently unavailable.")
ONE_JOB = [["roofers", "Tampa, FL", ""]]

def ids(ctx):
    return [r[0] for r in ctx.new_rows]

def marks(call):
    return [(d["range"], d["values"][0][0]) for d in call.json["data"]]

tests = suite(
    machine = chart,
    stubs = [
        queue(),
        places("row-2", place("ChIJplumbA", "Lone Star Plumbing"), place("ChIJplumbB", "Austin Drain Pros")),
        places("row-3", place("ChIJdent", "Mile High Dental")),
        places("row-4", place("ChIJroofA", "Bay Roofing")),
        stub_http(S.appending, json = {"updates": {"updatedRows": 1}}),
        stub_http(S.marking, json = {"totalUpdatedRows": 1}),
    ],
    scenarios = [
        scenario(
            name = "live_jobs_are_searched_appended_and_marked_done",
            context = {"spreadsheet_id": SHEET_ID},
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.backing_off]),
                assert_invoked(S.load_queue, times = 1, check = lambda call: call.url ==
                               SHEETS + "/values:batchGet?ranges=Queue!A2:D&ranges=Results!A2:A"),
                assert_invoked(S.searching, times = 3, check = lambda call: call.url == "https://places.googleapis.com/v1/places:searchText" and
                               call.method == "POST" and call.json["pageSize"] == 20 and " in " in call.json["textQuery"] and
                               "places.id" in call.headers["X-Goog-FieldMask"]),
                assert_invoked(S.appending, times = 1, check = lambda call: call.url ==
                               SHEETS + "/values/Results!A1:append?valueInputOption=RAW&insertDataOption=INSERT_ROWS" and
                               [r[0] for r in call.json["values"]] == ["ChIJplumbA", "ChIJplumbB", "ChIJdent", "ChIJroofA"] and
                               call.json["values"][0][1:] == ["Lone Star Plumbing", "Lone Star Plumbing St", "(512) 555-0100",
                               "https://chijplumba.biz", 4.6, 120, "https://maps.google.com/?cid=ChIJplumbA", "plumbers in Austin, TX", 2]),
                assert_invoked(S.marking, times = 1, check = lambda call: call.json["valueInputOption"] == "RAW" and marks(call) ==
                               [("Queue!C2:D2", "done"), ("Queue!C3:D3", "done"), ("Queue!C4:D4", "done")] and
                               call.json["data"][0]["values"][0][1] == DATE),
                assert_context(processed = 3, appended = 4, errored = 0, error = ""),
            ],
        ),
        scenario(
            name = "repeated_and_known_places_are_deduplicated",
            context = {"spreadsheet_id": SHEET_ID},
            stubs = [
                places("row-3", place("ChIJplumbB", "Austin Drain Pros"), place("ChIJdent", "Mile High Dental")),
                places("row-4", place("ChIJknownRoofer", "Already Listed Roofing"), place("ChIJroofA", "Bay Roofing")),
            ],
            expect = [
                assert_terminal(S.done),
                assert_context_where(lambda ctx: ids(ctx) == ["ChIJplumbA", "ChIJplumbB", "ChIJdent", "ChIJroofA"],
                                     label = "cross-search repeat and existing Results id dropped"),
                assert_context(appended = 4, processed = 3),
            ],
        ),
        scenario(
            name = "no_new_places_skips_append_but_marks_done",
            context = {"spreadsheet_id": SHEET_ID},
            stubs = [
                stub_http("row-2", json = {}),  # searchText omits `places` when nothing matches
                places("row-3"),
                places("row-4", place("ChIJknownRoofer", "Already Listed Roofing")),
            ],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.appending, times = 0),
                assert_invoked(S.marking, times = 1, check = lambda call: [s for _, s in marks(call)] == ["done", "done", "done"]),
                assert_context(appended = 0, processed = 3),
            ],
        ),
        scenario(
            name = "quota_error_retries_only_the_throttled_job",
            context = {"spreadsheet_id": SHEET_ID, "run_at": "2026-12-05T09:00:00Z"},
            stubs = [stub_sequence("row-3", items = [QUOTA(None), places(None, place("ChIJdent", "Mile High Dental"),
                                                                            place("ChIJroofA", "Bay Roofing"))])],
            steps = [assert_state(S.backing_off), advance_time("1999ms"), assert_state(S.backing_off), advance_time("1ms")],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.searching, S.appending, S.marking, S.backing_off, S.searching, S.appending, S.marking]),
                assert_invoked(S.searching, times = 4, label = "three jobs, then only row 3"),
                assert_invoked(S.appending, times = 2),
                assert_invoked(S.marking, times = 2, check = lambda call: call.json["data"][0]["values"][0][1] == "2026-12-05T09:00:00Z"),
                assert_context_where(lambda ctx: ctx.known_ids == ["ChIJknownRoofer", "ChIJplumbA", "ChIJplumbB", "ChIJroofA", "ChIJdent"],
                                     label = "each place appended exactly once; retry pass dedupes against the first append"),
                assert_context(appended = 4, processed = 3, attempt = 1, retry_jobs = []),
            ],
        ),
        scenario(
            name = "fully_throttled_batch_backs_off_through_5xx_and_transport_errors",
            context = {"spreadsheet_id": SHEET_ID},
            stubs = [
                queue(rows = ONE_JOB),
                stub_sequence("row-2", items = [QUOTA(None), UNAVAILABLE(None), stub_http(None, error = "connection reset"),
                                                places(None, place("ChIJroofA", "Bay Roofing"))]),
            ],
            steps = [advance_time("2s"), advance_time("4s"), assert_state(S.backing_off), advance_time("8s")],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.load_queue, S.searching, S.backing_off, S.searching, S.backing_off, S.searching, S.backing_off,
                                S.searching, S.appending, S.marking, S.done], exact = True),
                assert_invoked(S.searching, times = 4),
                assert_invoked(S.appending, times = 1),
                assert_invoked(S.marking, times = 1, check = lambda call: marks(call) == [("Queue!C2:D2", "done")]),
                assert_context(appended = 1, processed = 1, errored = 0, attempt = 3),
            ],
        ),
        scenario(
            name = "persistent_quota_marks_job_exhausted_and_finishes",
            context = {"spreadsheet_id": SHEET_ID, "max_retries": 2},
            stubs = [QUOTA("row-3")],
            steps = [advance_time("2s"), advance_time("4s")],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.searching, times = 5),
                assert_invoked(S.appending, times = 1),
                assert_invoked(S.marking, times = 2, check = lambda call: marks(call) in [
                    [("Queue!C2:D2", "done"), ("Queue!C4:D4", "done")],
                    [("Queue!C3:D3", "error: quota_exhausted")],
                ]),
                assert_context_where(lambda ctx: ctx.error_rows[0].detail.startswith("Quota exceeded"), label = "API message kept"),
                assert_context(appended = 3, processed = 3, errored = 1, retried_exhausted = 1),
            ],
        ),
        scenario(
            name = "bad_request_marks_error_row_without_retry",
            context = {"spreadsheet_id": SHEET_ID},
            stubs = [api_error("row-2", 400, "INVALID_ARGUMENT", "Invalid textQuery.")],
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.backing_off]),
                assert_invoked(S.marking, times = 1, check = lambda call: marks(call) ==
                               [("Queue!C3:D3", "done"), ("Queue!C4:D4", "done"), ("Queue!C2:D2", "error: 400")]),
                assert_context_where(lambda ctx: ctx.error_rows[0].detail == "Invalid textQuery.", label = "API message kept"),
                assert_context(processed = 3, errored = 1, appended = 2),
            ],
        ),
        scenario(
            name = "queue_read_not_found_fails",
            context = {"spreadsheet_id": SHEET_ID},
            stubs = [api_error(S.load_queue, 404, "NOT_FOUND", "Requested entity was not found.")],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.searching, times = 0),
                assert_context_where(lambda ctx: ctx.error.startswith("sheets batchGet HTTP 404") and "not found" in ctx.error,
                                     label = "status and body captured"),
            ],
        ),
        scenario(
            name = "append_forbidden_fails_before_marking",
            context = {"spreadsheet_id": SHEET_ID},
            stubs = [api_error(S.appending, 403, "PERMISSION_DENIED", "The caller does not have permission")],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.marking]),
                assert_context_where(lambda ctx: ctx.error.startswith("sheets append HTTP 403") and "does not have permission" in ctx.error,
                                     label = "status and body captured"),
            ],
        ),
        scenario(
            name = "status_write_failure_fails_after_append",
            context = {"spreadsheet_id": SHEET_ID},
            stubs = [stub_http(S.marking, error = "connection reset by peer")],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.appending, times = 1),
                assert_context(appended = 4),
                assert_context_where(lambda ctx: "connection reset by peer" in ctx.error, label = "transport error captured"),
            ],
        ),
        scenario(
            name = "unsafe_sheet_name_is_rejected_before_any_request",
            context = {"spreadsheet_id": SHEET_ID, "results_sheet": "Leads & Notes"},
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.load_queue, times = 0),
                assert_context_where(lambda ctx: "sheet names" in ctx.error, label = "config error explained"),
            ],
        ),
        scenario(
            name = "queue_beyond_batch_size_runs_in_successive_batches",
            context = {"spreadsheet_id": SHEET_ID, "batch_size": 2},
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.searching, times = 3),
                assert_invoked(S.appending, times = 2),
                assert_invoked(S.marking, times = 2),
                assert_context(processed = 3, appended = 4, jobs = []),
            ],
        ),
        scenario(
            name = "empty_queue_finishes_without_searching",
            context = {"spreadsheet_id": SHEET_ID},
            stubs = [queue(rows = [QUEUE[3], QUEUE[4]])],
            expect = [assert_terminal(S.done), assert_invoked(S.searching, times = 0), assert_invoked(S.appending, times = 0)],
        ),
    ],
)
