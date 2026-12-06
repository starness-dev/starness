# Offline tests for `cv-review-queue.star`. LLM outputs are stubs: these scenarios verify routing, the evidence and
# coverage guards, recruiter gating, and the Sheets payload, not the semantic quality of extraction.
#   starness test catalog/people_ops/cv-review-queue_test.star

load("cv-review-queue.star", "ReviewEvent", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "send_event",
    "stub_http",
    "stub_llm",
    "suite",
)

CV = "Ada Lovelace\nada@example.org\nStaff Engineer at Analytical Engines Ltd, 2015-2025.\nBuilt payment services in Go and Rust."
CTX = {"file_id": "cv123", "spreadsheet_id": "sheet456", "role_title": "Senior Backend Engineer",
       "criteria": ["5+ years backend", "Production Go or Rust", "Kubernetes operations"]}
FACTS = {"full_name": "Ada Lovelace", "email": "ada@example.org", "phone": "unknown", "location": "unknown",
         "current_title": "Staff Engineer", "years_experience": "10", "education": [], "skills": ["Go", "Rust"]}
YEARS = "Staff Engineer at Analytical Engines Ltd, 2015-2025."
GO = "Built payment services in Go and Rust."

def meta(mime):
    return stub_http(S.fetch_cv_meta, json = {"id": "cv123", "name": "ada-cv", "mimeType": mime, "webViewLink": "https://docs.google.com/document/d/cv123/edit"})

def crit(name, status, quote = ""):
    return {"criterion": name, "status": status, "evidence_quote": quote, "note": ""}

def criteria(*results):
    return stub_llm("assess_criteria", output = {"results": list(results)})

def row(call):
    return call.json["values"][0]

def statuses(ctx):
    return [r[1] for r in ctx.criteria_rows]

def manual_review(name, stubs, why, expect = []):
    return scenario(name = name, context = CTX, stubs = stubs,
                    steps = [assert_state(S.recruiter_review), send_event(ReviewEvent.HOLD, {"recruiter_notes": "Read the file myself"})],
                    expect = [
                        assert_terminal(S.reviewed),
                        assert_context(review = None, decision = "hold"),
                        assert_context_where(lambda ctx: why in ctx.notice, label = why),
                        assert_invoked(S.append_row, times = 1, check = lambda call: row(call)[5] == "manual_review" and row(call)[8] == "Read the file myself"),
                    ] + expect)

tests = suite(
    machine = chart,
    stubs = [
        meta("application/vnd.google-apps.document"),
        stub_http(S.fetch_cv_text, body = CV),
        stub_llm("extract_facts", output = FACTS),
        criteria(crit("5+ years backend", "met", YEARS), crit("Production Go or Rust", "met", GO), crit("Kubernetes operations", "unknown")),
        stub_llm(S.synthesize_review, output = {"summary": "Strong backend match.", "strengths": ["Go and Rust"], "concerns": [], "fit_score": 78}),
        stub_http(S.append_row, json = {"updates": {"updatedRows": 1}}),
    ],
    scenarios = [
        scenario(
            name = "waits_for_recruiter_without_touching_the_sheet",
            context = CTX,
            expect = [
                assert_quiescent(S.recruiter_review),
                assert_invoked(S.append_row, times = 0),
                assert_invoked(S.fetch_cv_text, check = lambda call: call.url.endswith("/files/cv123/export?mimeType=text/plain")),
                assert_context(parse_status = "parsed", notice = "1 criteria have no CV evidence and are marked unknown."),
            ],
        ),
        scenario(
            name = "recruiter_advances_and_row_is_appended_raw",
            context = CTX,
            stubs = [stub_llm("extract_facts", output = dict(FACTS, full_name = "=1+1"))],
            steps = [send_event(ReviewEvent.ADVANCE, {"recruiter_notes": "Schedule screen"})],
            expect = [
                assert_terminal(S.reviewed),
                assert_visited([S.fetch_cv_meta, S.fetch_cv_text, S.synthesize_review, S.recruiter_review, S.append_row]),
                assert_invoked(S.append_row, times = 1, check = lambda call: call.method == "POST" and
                    "/spreadsheets/sheet456/values/Candidates!A:I:append?valueInputOption=RAW&" in call.url and
                    row(call) == ["ada-cv", "https://docs.google.com/document/d/cv123/edit", "=1+1", "ada@example.org",
                                  "advance", "78", "1", "parsed", "Schedule screen"]),
            ],
        ),
        scenario(
            name = "recruiter_declines_with_notes",
            context = CTX,
            steps = [send_event(ReviewEvent.DECLINE, {"recruiter_notes": "No on-call experience"})],
            expect = [
                assert_terminal(S.reviewed),
                assert_invoked(S.append_row, times = 1, check = lambda call: row(call)[4] == "decline" and row(call)[8] == "No on-call experience"),
            ],
        ),
        scenario(
            name = "claim_without_cv_evidence_is_forced_unknown",
            context = CTX,
            stubs = [criteria(crit("5+ years backend", "met", YEARS), crit("Production Go or Rust", "met", GO),
                              crit("Kubernetes operations", "met", "Ran large Kubernetes clusters"))],  # quote not in the CV
            steps = [send_event(ReviewEvent.HOLD)],
            expect = [
                assert_context_where(lambda ctx: statuses(ctx) == ["met", "met", "unknown"] and ctx.criteria_rows[2][2] == "", label = "unsupported claim downgraded"),
                assert_invoked(S.append_row, check = lambda call: row(call)[6] == "1"),
            ],
        ),
        scenario(
            name = "skipped_and_invented_criteria_are_reconciled",
            context = CTX,
            stubs = [criteria(crit("Production Go or Rust", "met", GO), crit("Production Go or Rust", "not_met"), crit("Likes chess", "met", GO))],
            steps = [send_event(ReviewEvent.HOLD)],
            expect = [
                assert_context_where(lambda ctx: [r[0] for r in ctx.criteria_rows] == CTX["criteria"] and statuses(ctx) == ["unknown", "met", "unknown"],
                                     label = "one row per requested criterion"),
                assert_invoked(S.append_row, check = lambda call: row(call)[6] == "2"),
            ],
        ),
        manual_review("pdf_goes_to_manual_review", [meta("application/pdf")], "unsupported file type application/pdf",
                  [assert_context(parse_status = "unparseable"), assert_invoked("extract_facts", times = 0)]),
        manual_review("empty_document_goes_to_manual_review", [stub_http(S.fetch_cv_text, body = "   ")], "no readable text",
                  [assert_context(parse_status = "unparseable"), assert_invoked("extract_facts", times = 0)]),
        manual_review("synthesis_failure_goes_to_manual_review", [stub_llm(S.synthesize_review, error = "rate limited")], "rate limited"),
        scenario(
            name = "plain_text_cv_is_downloaded_directly",
            context = CTX,
            stubs = [meta("text/plain")],
            expect = [
                assert_quiescent(S.recruiter_review),
                assert_invoked(S.fetch_cv_text, check = lambda call: call.url.endswith("/files/cv123?alt=media&supportsAllDrives=true")),
            ],
        ),
        scenario(
            name = "analysis_failure_has_no_score_and_cancel_skips_sheet",
            context = CTX,
            stubs = [stub_llm("assess_criteria", error = "rate limited")],
            steps = [assert_state(S.recruiter_review), send_event(ReviewEvent.CANCEL)],
            expect = [
                assert_terminal(S.cancelled),
                assert_not_visited([S.synthesize_review, S.append_row]),
                assert_context(review = None),
                assert_context_where(lambda ctx: "rate limited" in ctx.notice and ctx.facts != None, label = "partial analysis surfaced"),
            ],
        ),
        scenario(
            name = "sheets_error_fails",
            context = CTX,
            stubs = [stub_http(S.append_row, status = 403, json = {"error": {"message": "The caller does not have permission"}})],
            steps = [send_event(ReviewEvent.ADVANCE)],
            expect = [
                assert_terminal(S.failed),
                assert_context_where(lambda ctx: "Sheets append HTTP 403" in ctx.error and "permission" in ctx.error, label = "sheets error captured"),
            ],
        ),
        scenario(
            name = "sheets_transport_error_fails",
            context = CTX,
            stubs = [stub_http(S.append_row, error = "connection reset")],
            steps = [send_event(ReviewEvent.ADVANCE)],
            expect = [assert_terminal(S.failed), assert_context_where(lambda ctx: "connection reset" in ctx.error, label = "transport error captured")],
        ),
        scenario(
            name = "drive_auth_error_fails",
            context = CTX,
            stubs = [stub_http(S.fetch_cv_meta, status = 401, json = {"error": {"message": "Invalid Credentials"}})],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.recruiter_review, S.append_row]),
                assert_context_where(lambda ctx: "Drive metadata HTTP 401" in ctx.error and "Invalid Credentials" in ctx.error, label = "auth error captured"),
            ],
        ),
    ],
)
