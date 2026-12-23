# Human-facing messages for ellinden-cli (ADR-0005, ADR-0019).
# Machine output (--json) never uses this catalog.

api-error = Error { $code } (HTTP { $status }): { $message }
api-error-request = Request ID: { $request_id }
api-error-retryable = This error is retryable. Repeat the same command with the same --idempotency-key.
replayed = This is the stored response of an earlier request with the same idempotency key.
missing-token = No token. Set ELLINDEN_TOKEN or pass --token-file.
unreadable-token = Could not read the token file { $path }.
invalid-input = The input is not a JSON object: { $reason }
unreadable-input = Could not read the input { $source }.
unreachable = Could not reach { $url }: { $reason }
unexpected-response = { $url } answered with HTTP { $status } and no Ellinden error object.
operations-header = Operations available on { $url }:
invalid-operation-name = The input is not a JSON object: operation names are lowercase snake_case
expected-object = The input is not a JSON object: expected an object
unreadable-stdin = Could not read the input standard input.
not-utf8 = { $source } is not UTF-8 text. Save it as UTF-8 and try again.
stdin-not-utf8 = Standard input is not UTF-8 text. Send it as UTF-8 and try again.
