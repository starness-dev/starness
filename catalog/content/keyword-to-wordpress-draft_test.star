# Offline tests for `keyword-to-wordpress-draft.star`. Wikipedia, OpenAI Images, WordPress, curl and the LLM are stubs:
# these scenarios cover the approval gate, revisions updating the same post, insufficient sourcing, retries without
# duplicate posts, and the image-failure fallback.
#   starness test catalog/content/keyword-to-wordpress-draft_test.star

load("keyword-to-wordpress-draft.star", "Event", "S", "chart")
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

CTX = {"keywords": "sourdough bread", "wp_url": "https://blog.mysite.org/"}
POSTS = "https://blog.mysite.org/wp-json/wp/v2/posts"

WIKI = stub_http(S.researching, status = 200, json = {"query": {"pages": [
    {"index": 2, "title": "Sourdough", "fullurl": "https://en.wikipedia.org/wiki/Sourdough", "extract": "Sourdough is bread made by fermenting dough."},
    {"index": 1, "title": "Leaven", "fullurl": "https://en.wikipedia.org/wiki/Leaven", "extract": "A leaven raises dough."},
    {"index": 3, "title": "Empty", "fullurl": "https://en.wikipedia.org/wiki/Empty", "extract": ""},
]}})

def article(title = "The Art of Sourdough", sufficient = True, gaps = []):
    return {"title": title, "html": "<h2>Intro</h2><p>Fermented dough.</p>", "excerpt": "Why sourdough rises.",
            "image_prompt": "Rustic sourdough loaf on a wooden board", "sufficient_sources": sufficient, "gaps": gaps}

IMAGE = stub_http(S.illustrating, status = 200, json = {"data": [{"url": "https://oaidalleapi.blob.core.windows.net/img.png"}]})
MEDIA = stub_cmd(S.uploading_media, exit_code = 0, stdout = '{"id": 77, "source_url": "https://blog.mysite.org/featured.png"}')
CREATED = stub_http(status = 201, json = {"id": 42, "link": "https://blog.mysite.org/?p=42"})
UPDATED = stub_http(status = 200, json = {"id": 42, "link": "https://blog.mysite.org/?p=42"})
PUBLISHED = stub_http(S.publishing, status = 200, json = {"id": 42, "link": "https://blog.mysite.org/the-art-of-sourdough/"})
UNAVAILABLE = stub_http(status = 503, json = {"code": "unavailable", "message": "Service Unavailable"})

def create_call(call):
    return call.method == "POST" and call.url == POSTS and call.json == {
        "title": "The Art of Sourdough", "content": "<h2>Intro</h2><p>Fermented dough.</p>",
        "excerpt": "Why sourdough rises.", "status": "draft", "featured_media": 77,
    }

tests = suite(
    machine = chart,
    stubs = [
        WIKI,
        stub_llm(S.writing, output = article()),
        IMAGE,
        MEDIA,
        stub_sequence(S.saving_draft, items = [CREATED, UPDATED], repeat_last = True),
        PUBLISHED,
    ],
    scenarios = [
        scenario(
            name = "approve_publishes_draft_with_featured_image",
            context = CTX,
            steps = [assert_state(S.awaiting_review), send_event(Event.APPROVE)],
            expect = [
                assert_terminal(S.published),
                assert_invoked(S.researching, check = lambda call: "gsrsearch=sourdough%20bread" in call.url and call.headers["User-Agent"].startswith("starness")),
                assert_invoked(S.writing, check = lambda call: "Leaven" in call.prompt and "Empty" not in call.prompt),
                assert_invoked(S.uploading_media, check = lambda call: call.cmd[:2] == ["sh", "-c"] and call.env_keys == ["IMG_URL", "WP_APP_PASSWORD", "WP_URL", "WP_USER"]),
                assert_invoked(S.saving_draft, times = 1, check = create_call),
                assert_invoked(S.publishing, times = 1, check = lambda call: call.url == POSTS + "/42" and call.json == {"status": "publish"}),
                assert_context(post_id = 42, media_id = 77, link = "https://blog.mysite.org/the-art-of-sourdough/", error = ""),
            ],
        ),
        scenario(
            name = "revise_updates_same_post_then_approve",
            context = CTX,
            stubs = [stub_sequence(S.writing, items = [stub_llm(output = article()), stub_llm(output = article(title = "Sourdough, Explained"))])],
            steps = [
                send_event(Event.REVISE, {"feedback": "Punchier title", "comments": [{"comment": "Explain levain"}]}),
                assert_state(S.awaiting_review),
                send_event(Event.APPROVE),
            ],
            expect = [
                assert_terminal(S.published),
                assert_invoked(S.writing, times = 2),
                assert_invoked(S.illustrating, times = 1),  # media is reused on revision
                assert_invoked(S.saving_draft, times = 2, check = lambda call: call.url == POSTS or (
                    call.url == POSTS + "/42" and call.json["title"] == "Sourdough, Explained" and call.json["featured_media"] == 77)),
                assert_context_where(lambda ctx: "Explain levain" in ctx.editor_notes, label = "review comments reach the writer"),
                assert_context(post_id = 42),
            ],
        ),
        scenario(
            name = "insufficient_sources_waits_for_editor_then_rejects",
            context = CTX,
            stubs = [stub_sequence(S.writing, items = [
                stub_llm(output = article(sufficient = False, gaps = ["No history of sourdough"])),
                stub_llm(output = article(sufficient = False, gaps = ["Still thin"])),
            ])],
            steps = [
                assert_state(S.needs_sourcing),
                send_event(Event.ADD_SOURCES, {"keywords": "sourdough history", "notes": "Ancient Egypt used wild yeast."}),
                assert_state(S.needs_sourcing),
                send_event(Event.CANCEL),
            ],
            expect = [
                assert_terminal(S.rejected),
                assert_invoked(S.researching, times = 2),
                assert_invoked(S.writing, times = 2),
                assert_context_where(lambda ctx: "Ancient Egypt" in ctx.editor_notes and len(ctx.sources) == 2, label = "notes kept, sources deduped"),
                assert_not_visited([S.saving_draft]),
                assert_context(reason = "Cancelled", keywords = "sourdough history", error = "Insufficient sources: Still thin"),
            ],
        ),
        scenario(
            name = "wordpress_503_retries_without_duplicate_posts",
            context = CTX,
            stubs = [
                stub_sequence(S.saving_draft, items = [UNAVAILABLE, UNAVAILABLE, CREATED]),
                stub_sequence(S.publishing, items = [stub_http(error = "connection reset"), PUBLISHED]),
            ],
            steps = [
                assert_state(S.wp_backoff),
                advance_time("1s"),
                assert_state(S.wp_backoff),
                advance_time("1999ms"),
                assert_state(S.wp_backoff),
                advance_time("1ms"),
                assert_state(S.awaiting_review),
                send_event(Event.APPROVE),
                assert_state(S.wp_backoff),
                advance_time("1s"),
            ],
            expect = [
                assert_terminal(S.published),
                assert_invoked(S.saving_draft, times = 3, check = create_call),  # creates only succeed once
                assert_invoked(S.publishing, times = 2, check = lambda call: call.url == POSTS + "/42"),
                assert_context(post_id = 42, attempt = 0, error = ""),
            ],
        ),
        scenario(
            name = "image_failure_saves_draft_without_featured_image",
            context = CTX,
            stubs = [stub_http(S.illustrating, status = 400, json = {"error": {"message": "content policy"}})],
            steps = [send_event(Event.REJECT, {"reason": "Off-brand tone"})],
            expect = [
                assert_terminal(S.rejected),
                assert_not_visited([S.uploading_media, S.publishing]),
                assert_invoked(S.saving_draft, times = 1, check = lambda call: "featured_media" not in call.json and call.json["status"] == "draft"),
                assert_context(media_id = 0, post_id = 42, reason = "Off-brand tone"),
            ],
        ),
        scenario(
            name = "wordpress_auth_error_fails_without_retry",
            context = CTX,
            stubs = [stub_sequence(S.saving_draft, items = [stub_http(status = 401, json = {"code": "rest_cannot_create", "message": "Sorry, you are not allowed to create posts."})])],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.wp_backoff]),
                assert_context(error = "HTTP 401: Sorry, you are not allowed to create posts."),
            ],
        ),
    ],
)
