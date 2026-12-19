"""Offline deterministic @starness/test suite for run_benchmark.star."""

load("run_benchmark.star", "S", "chart")
load("shared.star", "EnrichmentReport", "EscalatedInvoice")
load(
    "@starness/test",
    "assert_context_where",
    "assert_invoked",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "stub_cmd",
    "stub_statechart",
    "suite",
)

def _valid_items() -> list[EscalatedInvoice]:
    return [
        EscalatedInvoice(
            invoice_id = "INV-1002",
            account_id = "ACC-02",
            company = "Helios Freight",
            tier = "growth",
            amount_usd = 6800,
            days_overdue = 45,
            ticket_id = "ESC-INV-1002",
            priority = "high",
            csm_email = "devon@example.com",
            outreach_note = "Send updated W-9 and re-confirm PO with the new CFO.",
        ),
        EscalatedInvoice(
            invoice_id = "INV-1005",
            account_id = "ACC-05",
            company = "Vanguard Grid",
            tier = "enterprise",
            amount_usd = 14500,
            days_overdue = 63,
            ticket_id = "ESC-INV-1005",
            priority = "critical",
            csm_email = "maya@example.com",
            outreach_note = "Coordinate with executive sponsor ahead of upcoming 45-day renewal.",
        ),
        EscalatedInvoice(
            invoice_id = "INV-1008",
            account_id = "ACC-08",
            company = "Redwood Logistics",
            tier = "growth",
            amount_usd = 4900,
            days_overdue = 38,
            ticket_id = "ESC-INV-1008",
            priority = "high",
            csm_email = "jordan@example.com",
            outreach_note = "Follow up on NetSuite ERP migration backlog with AP lead.",
        ),
        EscalatedInvoice(
            invoice_id = "INV-1012",
            account_id = "ACC-12",
            company = "Cinder Analytics",
            tier = "growth",
            amount_usd = 9200,
            days_overdue = 31,
            ticket_id = "ESC-INV-1012",
            priority = "high",
            csm_email = "jordan@example.com",
            outreach_note = "Resubmit invoice PDF with PO-8841 attached to procurement portal.",
        ),
        EscalatedInvoice(
            invoice_id = "INV-1016",
            account_id = "ACC-04",
            company = "Kestrel Bio",
            tier = "growth",
            amount_usd = 2500,
            days_overdue = 30,
            ticket_id = "ESC-INV-1016",
            priority = "high",
            csm_email = "devon@example.com",
            outreach_note = "Share revised Q3 seat overage line item to unblock payment.",
        ),
        EscalatedInvoice(
            invoice_id = "INV-1021",
            account_id = "ACC-09",
            company = "Apex Foundry",
            tier = "enterprise",
            amount_usd = 11400,
            days_overdue = 74,
            ticket_id = "ESC-INV-1021",
            priority = "critical",
            csm_email = "maya@example.com",
            outreach_note = "Escalate second consecutive late payment for VP Finance review.",
        ),
    ]

VALID_REPORT = EnrichmentReport(
    matched_count = 6,
    total_overdue_usd = 49300,
    items = _valid_items(),
    executive_summary = "Six overdue invoices totaling $49,300 met escalation criteria across two enterprise and four growth accounts.",
)

PARTIAL_REPORT = EnrichmentReport(
    matched_count = 5,
    total_overdue_usd = 46800,
    items = _valid_items()[:5],
    executive_summary = "Five overdue invoices totaling $46,800 met escalation criteria.",
)

tests = suite(
    machine = chart,
    stubs = [
        stub_cmd(S.start_service, stdout = "99999\n"),
        stub_cmd(S.stop_service, stdout = ""),
        stub_cmd(S.emit_report, stdout = "ok\n"),
        stub_statechart(
            S.run_deterministic,
            final_state = "done",
            output = VALID_REPORT,
            usage = {"input_tokens": 1400, "output_tokens": 400, "reported_cost_usd": 0.0024},
        ),
        stub_statechart(
            S.run_agent_llm,
            final_state = "done",
            output = VALID_REPORT,
            usage = {"input_tokens": 13800, "output_tokens": 2400, "reported_cost_usd": 0.0210},
        ),
        stub_statechart(
            S.run_agent_acp,
            final_state = "done",
            output = VALID_REPORT,
            usage = {"input_tokens": 38000, "output_tokens": 4000, "reported_cost_usd": 0.0580},
        ),
    ],
    scenarios = [
        scenario(
            name = "three_way_benchmark_grades_and_reports_savings",
            expect = [
                assert_terminal(S.done),
                assert_visited([
                    S.run_deterministic,
                    S.run_agent_llm,
                    S.run_agent_acp,
                    S.stop_service,
                    S.emit_report,
                    S.done,
                ]),
                assert_invoked(S.start_service, times = 1),
                assert_invoked(S.run_deterministic, times = 1),
                assert_invoked(S.run_agent_llm, times = 1),
                assert_invoked(S.run_agent_acp, times = 1),
                assert_invoked(S.stop_service, times = 1),
                assert_context_where(
                    lambda ctx: (
                        len(ctx.results) == 3
                        and ctx.results[0].variant == "deterministic"
                        and ctx.results[0].passed
                        and ctx.results[0].total_tokens == 1800
                        and ctx.results[1].variant == "agent_llm"
                        and ctx.results[1].total_tokens == 16200
                        and ctx.results[2].variant == "agent_acp"
                        and ctx.results[2].total_tokens == 42000
                        and "1.0x" in ctx.markdown_table
                        and "9.0x" in ctx.markdown_table
                        and "23.3x" in ctx.markdown_table
                    ),
                    label = "3-way token counts and savings ratios match",
                ),
            ],
        ),
        scenario(
            name = "two_way_benchmark_skips_acp_when_disabled",
            context = {"manage_service": False, "include_acp": False},
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.start_service, times = 0),
                assert_invoked(S.run_deterministic, times = 1),
                assert_invoked(S.run_agent_llm, times = 1),
                assert_invoked(S.run_agent_acp, times = 0),
                assert_context_where(
                    lambda ctx: len(ctx.results) == 2 and "`agent_acp`" not in ctx.markdown_table,
                    label = "only 2 variants recorded when include_acp=False",
                ),
            ],
        ),
        scenario(
            name = "catches_probabilistic_boundary_miss",
            context = {"manage_service": False, "include_acp": False},
            stubs = [
                stub_statechart(
                    S.run_agent_llm,
                    final_state = "done",
                    output = PARTIAL_REPORT,
                    usage = {"input_tokens": 12000, "output_tokens": 2000, "reported_cost_usd": 0.0180},
                ),
            ],
            expect = [
                assert_terminal(S.done),
                assert_context_where(
                    lambda ctx: (
                        ctx.results[0].passed
                        and not ctx.results[1].passed
                        and "matched_count=5" in ctx.results[1].grade_notes
                    ),
                    label = "boundary miss caught by deterministic grader",
                ),
            ],
        ),
    ],
)
