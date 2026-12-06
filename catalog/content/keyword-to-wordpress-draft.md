# Research Keywords and Prepare WordPress Drafts: setup

Companion to [`keyword-to-wordpress-draft.star`](keyword-to-wordpress-draft.star).

1. Search Wikipedia (MediaWiki Action API, `generator=search` + plain-text `extracts`) for `keywords`.
2. Write the article with `model` (default `gpt-6-luna`) using only those extracts plus editor notes. If the model
   reports `sufficient_sources = false`, the run waits in `needs_sourcing`: the editor refines keywords and/or adds
   notes (`ADD_SOURCES`) to research again, or cancels.
3. Generate a featured image with `image_model` (default `dall-e-3`, URL response) and stream it straight into
   `/wp-json/wp/v2/media` with `curl`. Any image failure just saves the draft without a featured image.
4. Create the post with `status: draft`. The returned post id is stored immediately; revisions and retries update
   `/posts/{id}`, so no duplicate posts are created.
5. The editor reviews: **Publish** (`APPROVE`), **Request revision** (`REVISE`, comments go back to the writer and the
   same post is updated), or **Reject** (`REJECT`, the post stays a draft).

WordPress writes are retried on 429, 5xx, and network errors with 1 s, 2 s, 4 s… backoff up to `max_attempts`
(default 4); other 4xx responses fail the run.

## Secrets

Create an [Application Password](https://make.wordpress.org/core/2020/11/05/application-passwords-integration-guide/)
under **Users → Profile** for an account that can publish posts and upload media.

```bash
export OPENAI_API_KEY=sk-...                 # images (and the LLM when `model` is an OpenAI model)
export WP_USER=editor WP_APP_PASSWORD='abcd efgh ijkl mnop qrst uvwx'
export WP_BASIC_AUTH=$(printf '%s:%s' "$WP_USER" "$WP_APP_PASSWORD" | base64)
```

Swap `model` for another provider and set its key (`ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, …) instead.

## Running

```bash
starness check catalog/content/keyword-to-wordpress-draft.star --ui catalog/content/keyword-to-wordpress-draft.ui.json
starness test catalog/content/keyword-to-wordpress-draft_test.star
starness run catalog/content/keyword-to-wordpress-draft.star -i --ui catalog/content/keyword-to-wordpress-draft.ui.json \
  --context '{"keywords": "sourdough bread", "wp_url": "https://blog.yoursite.com", "target_words": 1200}'
```
