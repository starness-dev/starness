# Read-Only Natural-Language Database Analyst — setup

Companion to [`postgres-natural-language-analyst.star`](postgres-natural-language-analyst.star).

The workflow assumes the database itself enforces safety. The `.star` file's decision gate and table
allowlist only screen requests early. The real boundary is:

- [Postgres MCP Pro](https://github.com/crystaldba/postgres-mcp), run as `uvx postgres-mcp --access-mode=restricted`.
  Restricted mode runs each `execute_sql` call in a read-only transaction with a server-side execution time limit.
- A dedicated login role with `SELECT` on the allowlisted tables only, read-only transactions by default, and a
  statement timeout.
- A row cap: the workflow wraps each approved query as `SELECT * FROM (<draft>) AS q LIMIT max_rows` and then uses
  that exact SQL for both execution and explanation.
- An output cap: the result text is cut at `max_chars`. The explanation prompt includes the row cap and whether the
  text was cut, so the model can say when it is answering from partial data.

## 1. Prerequisites

```bash
curl -LsSf https://astral.sh/uv/install.sh | sh   # provides `uvx`
```

## 2. Fixture schema (matches the default `schema_hint`)

Skip this if you point the workflow at an existing database. In that case, update `allowed_tables`,
`schema_hint`, and the grants below **together**.

```sql
CREATE TABLE customers (id bigserial PRIMARY KEY, name text NOT NULL, region text, created_at timestamptz DEFAULT now());
CREATE TABLE products  (id bigserial PRIMARY KEY, sku text UNIQUE NOT NULL, name text NOT NULL, price_cents integer NOT NULL);
CREATE TABLE orders    (id bigserial PRIMARY KEY, customer_id bigint REFERENCES customers(id), status text NOT NULL,
                        total_cents integer NOT NULL, created_at timestamptz DEFAULT now(), shipped_at timestamptz);
```

## 3. Read-only role (as a DB admin)

```sql
CREATE ROLE analyst_ro LOGIN PASSWORD '...';
ALTER ROLE analyst_ro SET default_transaction_read_only = on;
ALTER ROLE analyst_ro SET statement_timeout = '15s';
GRANT USAGE ON SCHEMA public TO analyst_ro;
GRANT SELECT ON public.orders, public.customers, public.products TO analyst_ro;
```

## 4. Secrets and run

```bash
export POSTGRES_CONNECTION_URL=postgresql://analyst_ro:...@host:5432/db
export OPENAI_API_KEY=sk-...
starness run catalog/data/postgres-natural-language-analyst.star --events-stdin
{"type":"QUESTION","text":"How many orders shipped last week?"}
{"type":"END"}
```

`CANCEL` aborts an in-flight request and returns to `receive_request`. Built-in Starness traces (`--trace`, or
SQLite under `starness serve`) provide the audit trail.
