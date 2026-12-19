#!/usr/bin/env python3
"""Zero-dependency local mock CRM & Escalation service for the spreadsheet enrichment benchmark.

Endpoints:
  GET  /health                  -> {"ok": true}
  GET  /accounts/<account_id>   -> account record from fixtures/accounts.json
  POST /escalations             -> deterministic escalation ticket JSON
"""

import json
import os
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

FIXTURES_DIR = Path(__file__).resolve().parent
ACCOUNTS = json.loads((FIXTURES_DIR / "accounts.json").read_text(encoding="utf-8"))


class BenchmarkHandler(BaseHTTPRequestHandler):
    def log_message(self, format: str, *args) -> None:  # noqa: A002
        # Quiet by default unless BENCHMARK_VERBOSE=1
        if os.environ.get("BENCHMARK_VERBOSE") == "1":
            super().log_message(format, *args)

    def _send_json(self, status: int, payload: dict) -> None:
        body = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:
        path = self.path.split("?", 1)[0]
        if path == "/health":
            self._send_json(200, {"ok": True})
            return
        if path.startswith("/accounts/"):
            account_id = path[len("/accounts/") :].strip("/")
            acct = ACCOUNTS.get(account_id)
            if acct is None:
                self._send_json(404, {"error": f"unknown account_id: {account_id}"})
                return
            self._send_json(200, acct)
            return
        self._send_json(404, {"error": f"not found: {path}"})

    def do_POST(self) -> None:
        path = self.path.split("?", 1)[0]
        if path != "/escalations":
            self._send_json(404, {"error": f"not found: {path}"})
            return
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length > 0 else b"{}"
        try:
            req = json.loads(raw.decode("utf-8"))
        except Exception as exc:
            self._send_json(400, {"error": f"invalid json: {exc}"})
            return

        invoice_id = str(req.get("invoice_id", "")).strip()
        account_id = str(req.get("account_id", "")).strip()
        amount_usd = int(req.get("amount_usd", 0))
        days_overdue = int(req.get("days_overdue", 0))

        acct = ACCOUNTS.get(account_id)
        if not invoice_id or acct is None:
            self._send_json(
                400,
                {"error": "invoice_id and valid account_id are required"},
            )
            return

        priority = (
            "critical"
            if (acct["tier"] == "enterprise" or amount_usd >= 10000 or days_overdue >= 60)
            else "high"
        )
        self._send_json(
            200,
            {
                "ticket_id": f"ESC-{invoice_id}",
                "invoice_id": invoice_id,
                "account_id": account_id,
                "priority": priority,
                "owner": acct["csm_email"],
            },
        )


def main() -> None:
    port = int(sys.argv[1]) if len(sys.argv) > 1 else int(os.environ.get("PORT", "18765"))
    server = ThreadingHTTPServer(("127.0.0.1", port), BenchmarkHandler)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
