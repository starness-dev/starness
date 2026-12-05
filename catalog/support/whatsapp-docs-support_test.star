# Offline tests for `whatsapp-docs-support.star`. WhatsApp Graph, Drive export, the download, LLMs, and the gate are stubs.
#   starness test catalog/support/whatsapp-docs-support_test.star

load("whatsapp-docs-support.star", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_invoked",
    "assert_not_visited",
    "assert_terminal",
    "decision_answer",
    "scenario",
    "stub_cmd",
    "stub_decision",
    "stub_http",
    "stub_llm",
    "suite",
)

BASE = {"doc_id": "1DocId", "phone_number_id": "106540352242922", "support_contact": "help@acme.io"}
QUESTION = "How do I reset my device?"
REPLY = "Hold the power button for 10 seconds until the LED blinks blue, then release."
ANSWERED = REPLY + "\n\nSource: Resetting your device"
ESCALATED = ("Sorry, I couldn't find a reliable answer to that in our product documentation. " +
             "For help, please contact help@acme.io.")
DOC = "Resetting your device\nHold the power button for 10 seconds until the LED blinks blue.\n\nShipping\nOrders ship within two business days.\n"
MEDIA_URL = "https://lookaside.fbsbx.com/whatsapp_business/attachments/?mid=1"

def ctx_with(message):
    return dict(BASE, message = dict({"from": "15551234567", "id": "wamid.ABC"}, **message))

TEXT = ctx_with({"type": "text", "text": {"body": QUESTION}})

def media_ctx(kind, mime, caption = ""):
    media = {"id": "998877", "mime_type": mime}
    if caption:
        media["caption"] = caption
    return ctx_with({"type": kind, kind: media})

def media_lookup(mime):
    return stub_http(S.resolving_media, status = 200, json = {"url": MEDIA_URL, "mime_type": mime, "id": "998877"})

def draft(answerable = True, cited = "Resetting your device"):
    return stub_llm(S.drafting_reply, output = {"reply": REPLY, "cited_section": cited, "answerable": answerable})

def gate(grounded = "yes", p = 0.95, disposition = "answer", refused = False):
    return stub_decision(S.verifying_reply, answers = {
        "grounded": decision_answer(grounded, prob = p, refused = refused),
        "disposition": decision_answer(disposition, prob = 0.9),
    })

def sent(text):
    return assert_invoked(S.sending_reply, times = 1, check = lambda call: call.json["text"]["body"] == text and
        call.url == "https://graph.facebook.com/v21.0/106540352242922/messages" and
        call.json["to"] == "15551234567" and call.json["context"]["message_id"] == "wamid.ABC")

def escalates(name, reason, context = TEXT, stubs = []):
    return scenario(name = name, context = context, stubs = stubs, expect = [
        assert_terminal(S.resolved), sent(ESCALATED), assert_context(outcome = "escalated", escalation_reason = reason),
    ])

def fails(name, error, context = TEXT, stubs = []):
    return scenario(name = name, context = context, stubs = stubs, expect = [
        assert_terminal(S.failed), assert_context(error = error, media_b64 = ""),
    ])

def media_answered(kind, mime, caption = ""):
    return scenario(
        name = kind + "_extracted_then_answered",
        context = media_ctx(kind, mime, caption),
        stubs = [media_lookup(mime.split(";")[0])],
        expect = [
            assert_terminal(S.resolved),
            assert_invoked(S.resolving_media, check = lambda call: call.url == "https://graph.facebook.com/v21.0/998877"),
            assert_invoked(S.downloading_media, check = lambda call: call.cmd[-1] == MEDIA_URL and call.env_keys == ["WHATSAPP_ACCESS_TOKEN"]),
            assert_invoked(S.extracting_media, check = lambda call: (caption in call.prompt) if caption else ("caption" not in call.prompt)),
            assert_context(mime_type = mime.split(";")[0], media_b64 = "", question = QUESTION, outcome = "answered"),
            sent(ANSWERED),
        ],
    )

tests = suite(
    machine = chart,
    stubs = [
        media_lookup("audio/ogg"),
        stub_cmd(S.downloading_media, stdout = "T2dnUwACAAAAAAAA\n"),
        stub_llm(S.extracting_media, output = {"text": QUESTION, "clear": True, "kind": "voice"}),
        stub_http(S.fetching_docs, status = 200, body = DOC),
        draft(),
        gate(),
        stub_http(S.sending_reply, status = 200, json = {"messages": [{"id": "wamid.OUT"}]}),
    ],
    scenarios = [
        scenario(
            name = "text_question_answered_with_citation",
            context = TEXT,
            expect = [
                assert_terminal(S.resolved),
                assert_not_visited([S.resolving_media, S.extracting_media]),
                assert_invoked(S.fetching_docs, check = lambda call: call.url == "https://www.googleapis.com/drive/v3/files/1DocId/export?mimeType=text/plain"),
                assert_invoked(S.drafting_reply, check = lambda call: DOC.strip() in call.prompt and QUESTION in call.prompt),
                assert_invoked(S.verifying_reply, check = lambda call: call.evidence["cited_section"] == "Resetting your device"),
                sent(ANSWERED),
                assert_context(outcome = "answered", cited_section = "Resetting your device", error = ""),
            ],
        ),
        media_answered("audio", "audio/ogg; codecs=opus"),
        media_answered("image", "image/jpeg", caption = "my device won't turn on"),
        media_answered("document", "application/pdf", caption = "manual page"),
        # Unsupported input, unclear media, and draft-level refusals escalate without calling the gate.
        escalates("non_pdf_document_escalates", "unsupported_message",
                  context = media_ctx("document", "application/vnd.ms-excel")),
        escalates("sticker_escalates", "unsupported_message", context = ctx_with({"type": "sticker", "sticker": {"id": "1"}})),
        escalates("unclear_image_escalates", "unclear_attachment", context = media_ctx("image", "image/png"),
                  stubs = [media_lookup("image/png"), stub_llm(S.extracting_media, output = {"text": "", "clear": False, "kind": "image"})]),
        escalates("answer_not_in_docs_escalates", "not_in_docs", stubs = [draft(answerable = False, cited = "")]),
        escalates("unknown_citation_escalates", "unverified_citation", stubs = [draft(cited = "Warranty")]),
        # Calibrated gate.
        escalates("low_confidence_escalates", "low_confidence", stubs = [gate(p = 0.7)]),
        escalates("out_of_scope_escalates", "out_of_scope", stubs = [gate(disposition = "out_of_scope")]),
        escalates("ungrounded_draft_escalates", "not_grounded", stubs = [gate(grounded = "no", p = 0.9)]),
        escalates("refused_gate_escalates", "not_grounded", stubs = [gate(refused = True)]),
        # Failures land in `failed` with the error captured and no lingering media payload.
        fails("media_lookup_error_fails", "HTTP 404: media not found", context = media_ctx("image", "image/jpeg"),
              stubs = [stub_http(S.resolving_media, status = 404, body = "media not found")]),
        fails("media_download_error_fails", "media download failed: curl: (22) The requested URL returned error: 401",
              context = media_ctx("audio", "audio/ogg"),
              stubs = [stub_cmd(S.downloading_media, exit_code = 22, stderr = "curl: (22) The requested URL returned error: 401\n")]),
        fails("extraction_error_fails", "service `__starness_builtin_llm__`: STUB_ERROR: model rejected attachment", context = media_ctx("audio", "audio/ogg"),
              stubs = [stub_llm(S.extracting_media, error = "model rejected attachment")]),
        fails("docs_api_error_fails", "HTTP 403: PERMISSION_DENIED", stubs = [stub_http(S.fetching_docs, status = 403, body = "PERMISSION_DENIED")]),
        fails("send_error_fails", "HTTP 400: invalid recipient", stubs = [stub_http(S.sending_reply, status = 400, body = "invalid recipient")]),
    ],
)
