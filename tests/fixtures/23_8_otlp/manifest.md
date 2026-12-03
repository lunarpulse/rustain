# 23-8 OTLP reference receipts

Two sanitized exchanges captured from an **independent reference peer**, not from Rustain. Each file is `{"request": <OTLP/HTTP JSON body>, "response": <collector reply body>}` for one benign candidate DTO.

| File | Signal / path | SHA-256 | Response |
|---|---|---|---|
| `usage-ok.json` | logs, `POST /v1/logs` | `9aba0a2ef287a61c24120f1be554948e91dc1517cf8fb94c8cf7a58d5867d253` | HTTP 200, `application/json`, `{"partialSuccess":{}}` |
| `trace-ok.json` | traces, `POST /v1/traces` | `cf0c90dae01184970297daac1c4b1ab7496d2514d3619e739e79fedbe313e38b` | HTTP 200, `application/json`, `{"partialSuccess":{}}` |

Source receipts are byte-identical copies of `logs-exchange.json` and `traces-exchange.json`.

## Reference peer

- Official OpenTelemetry Collector release `v0.120.0`, asset `otelcol_0.120.0_linux_amd64.tar.gz`, checked against the published SHA-256 `542120312dd55a68239aef9e28a8516ff5024e92c9b58679511c0adcf4511694`.
- The native binary reports version **0.120.1**.
- Transport: trusted HTTPS loopback; the `debug` exporter (verbosity detailed) independently decoded both signals.

## What these files are, and are not

- They are the shape **candidate DTOs** took on a real Collector. They are not Rustain output; the numbers (`tokensIn` 7, `tokensOut` 2, fixed trace/span IDs, 1700000000 s) are the candidate's.
- The test uses them as (a) the structural reference for the requests the real `rustain export --otlp-endpoint` sends (compared by key set, nesting and value types, attribute order ignored), and (b) the reply body a scripted collector returns.
- They do **not** prove W4. The real Rustain export against the real Collector is a separate run (integrator scratch asset); keep that exchange, the decoded fields, the Collector revision/digest, the binding and the command with the story evidence.
- No private key, certificate, host path or credential is part of these files.
