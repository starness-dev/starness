# Offline tests for `drive-docs-rag.star`. Drive, Gemini, Pinecone, the evidence gate, and the answer model are stubs.
#   starness test catalog/knowledge/drive-docs-rag_test.star

load("drive-docs-rag.star", "RagEvent", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "decision_answer",
    "scenario",
    "send_event",
    "stub_decision",
    "stub_http",
    "stub_llm",
    "stub_sequence",
    "suite",
)

HOST = "company-docs-abc123.svc.aped-4627-b74a.pinecone.io"
POLICY = "Employees accrue 1.5 vacation days per month. " * 60  # 2,820 chars -> chunks at 0, 1000, 2000
CHUNK = "Employees accrue 1.5 vacation days per month and may carry over up to 5 days."
QUOTE = "may carry over up to 5 days"

def changed(file_id = "pto", mime = "application/vnd.google-apps.document"):
    return send_event(RagEvent.DRIVE_FILE_CHANGED, {"file_id": file_id, "file_name": "PTO Policy", "mime_type": mime})

def ask(question = "How many vacation days can I carry over?"):
    return send_event(RagEvent.ASK_QUESTION, {"question": question})

def embeddings(n, dims = 768):
    return stub_http(S.embed_chunks, status = 200, json = {"embeddings": [{"values": [0.1] * dims} for _ in range(n)]})

def matches(*scores):
    return stub_http(status = 200, json = {"matches": [
        {"id": "pto#chunk_%d" % i, "score": s, "metadata": {"file_id": "pto", "file_name": "PTO Policy", "chunk_index": i, "text": CHUNK}}
        for i, s in enumerate(scores)
    ]})

def reply(*citations):
    return stub_llm(output = {"answer": "You can carry over up to 5 days.", "citations": [
        {"chunk_id": c[0], "quote": c[1]} for c in citations
    ]})

def gate(answer, p, is_refused = False):
    return stub_decision(answers = {"supported": decision_answer(answer, prob = p, refused = is_refused)})

def upsert_ok(call):
    ids = [v["id"] for v in call.json["vectors"]]
    meta = call.json["vectors"][2]["metadata"]
    return call.url == "https://%s/vectors/upsert" % HOST and call.json["namespace"] == "company-docs" and \
        ids == ["pto#chunk_0", "pto#chunk_1", "pto#chunk_2"] and meta["chunk_index"] == 2 and meta["file_name"] == "PTO Policy"

tests = suite(
    machine = chart,
    stubs = [
        stub_http(S.fetch_document, status = 200, body = POLICY),
        embeddings(3),
        stub_http(S.delete_stale, status = 200, json = {}),
        stub_http(S.upsert_vectors, status = 200, json = {"upsertedCount": 3}),
        stub_http(S.embed_query, status = 200, json = {"embedding": {"values": [0.3] * 768}}),
        stub_sequence(S.retrieve_passages, items = [matches(0.91, 0.42)], repeat_last = True),
        stub_sequence(S.verify_evidence, items = [gate("yes", 0.93)], repeat_last = True),
        stub_sequence(S.generate_answer, items = [reply(("pto#chunk_0", QUOTE))], repeat_last = True),
    ],
    scenarios = [
        scenario(
            name = "indexes_changed_google_doc",
            context = {"pinecone_host": HOST},
            steps = [changed()],
            expect = [
                assert_quiescent(S.ready),
                assert_invoked(S.fetch_document, check = lambda call: call.url.endswith("/files/pto/export?mimeType=text/plain")),
                assert_invoked(S.embed_chunks, check = lambda call: len(call.json["requests"]) == 3 and
                    call.json["requests"][0]["taskType"] == "RETRIEVAL_DOCUMENT" and call.json["requests"][0]["outputDimensionality"] == 768),
                assert_invoked(S.delete_stale, times = 1, check = lambda call: call.json == {"filter": {"file_id": {"$eq": "pto"}}, "namespace": "company-docs"}),
                assert_invoked(S.upsert_vectors, times = 1, check = upsert_ok),
                assert_context(status = "indexed", error = "", chunks = [], vectors = []),
            ],
        ),
        scenario(
            name = "emptied_file_only_purges_its_vectors",
            stubs = [stub_http(S.fetch_document, status = 200, body = "  \n ")],
            steps = [changed("notes", mime = "text/markdown")],
            expect = [
                assert_invoked(S.fetch_document, check = lambda call: call.url.endswith("/files/notes?alt=media")),
                assert_invoked(S.delete_stale, times = 1, check = lambda call: call.json["filter"] == {"file_id": {"$eq": "notes"}}),
                assert_not_visited([S.embed_chunks, S.upsert_vectors]),
                assert_context(status = "deleted", error = ""),
            ],
        ),
        scenario(
            name = "chunk_limit_boundary_rejects_before_deleting",
            stubs = [
                stub_sequence(S.fetch_document, items = [stub_http(status = 200, body = "x" * 100000), stub_http(status = 200, body = "x" * 100001)]),
                embeddings(100),
            ],
            steps = [changed(), changed()],  # 100 chunks are indexed; 101 chunks are rejected
            expect = [
                assert_quiescent(S.ready),
                assert_invoked(S.embed_chunks, times = 1, check = lambda call: len(call.json["requests"]) == 100),
                assert_invoked(S.delete_stale, times = 1),
                assert_context(status = "error", error = "pto splits into 101 chunks (limit 100); not indexed, existing vectors kept"),
            ],
        ),
        scenario(
            name = "embedding_count_mismatch_keeps_existing_vectors",
            stubs = [embeddings(2)],
            steps = [changed()],
            expect = [
                assert_not_visited([S.delete_stale, S.upsert_vectors]),
                assert_context(status = "error", vectors = []),
                assert_context_where(lambda ctx: "do not match 3 chunks x 768 dims" in ctx.error, label = "mismatch reported"),
            ],
        ),
        scenario(
            name = "delete_failure_skips_upsert",
            stubs = [stub_http(S.delete_stale, status = 500, body = "internal error")],
            steps = [changed()],
            expect = [
                assert_quiescent(S.ready),
                assert_not_visited([S.upsert_vectors]),
                assert_context(status = "error", error = "HTTP 500: internal error", vectors = []),
            ],
        ),
        scenario(
            name = "answers_with_verified_citations",
            context = {"pinecone_host": HOST},
            steps = [ask()],
            expect = [
                assert_invoked(S.embed_query, check = lambda call: call.json["taskType"] == "RETRIEVAL_QUERY" and call.json["outputDimensionality"] == 768),
                assert_invoked(S.retrieve_passages, check = lambda call: call.url == "https://%s/query" % HOST and
                    call.json["namespace"] == "company-docs" and call.json["topK"] == 6 and call.json["includeMetadata"]),
                assert_context_where(lambda ctx: [p.id for p in ctx.passages] == ["pto#chunk_0"], label = "low-score match filtered"),
                assert_context(status = "answered", answer = "You can carry over up to 5 days.",
                               citations = [["PTO Policy", "pto#chunk_0", QUOTE]], query_vector = []),
            ],
        ),
        scenario(
            name = "fabricated_quote_rejects_whole_answer",
            stubs = [stub_sequence(S.generate_answer, items = [reply(("pto#chunk_0", QUOTE), ("pto#chunk_0", "Unused days are paid out in cash"))])],
            steps = [ask()],
            expect = [assert_context(status = "unverified_citations", citations = [])],
        ),
        scenario(
            name = "missing_or_unknown_citations_rejected",
            stubs = [stub_sequence(S.generate_answer, items = [reply(), reply(("handbook#chunk_9", QUOTE))])],
            steps = [ask(), ask()],
            expect = [
                assert_invoked(S.generate_answer, times = 2),
                assert_context(status = "unverified_citations", citations = []),
                assert_context_where(lambda ctx: "narrower question" in ctx.answer, label = "declines"),
            ],
        ),
        scenario(
            name = "weak_evidence_declines_without_llm",
            stubs = [
                stub_sequence(S.retrieve_passages, items = [matches(0.9), matches(0.9), matches(0.9), matches(0.41, 0.33)]),
                stub_sequence(S.verify_evidence, items = [gate("no", 0.9), gate("yes", 0.9, is_refused = True), gate("yes", 0.6)]),
            ],
            steps = [ask(), ask(), ask(), ask("What is the Mars office parking policy?")],
            expect = [
                assert_invoked(S.verify_evidence, times = 3),  # the all-low-score retrieval never reaches the gate
                assert_not_visited([S.generate_answer]),
                assert_context(status = "insufficient_evidence", citations = []),
            ],
        ),
        scenario(
            name = "transport_error_then_next_question_succeeds",
            stubs = [stub_sequence(S.embed_query, items = [
                stub_http(error = "connection reset"), stub_http(status = 200, json = {"embedding": {"values": [0.3] * 768}}),
            ])],
            steps = [ask(), ask()],
            expect = [
                assert_quiescent(S.ready),
                assert_invoked(S.embed_query, times = 2),
                assert_invoked(S.retrieve_passages, times = 1),
                assert_context(status = "answered", error = ""),
            ],
        ),
    ],
)
