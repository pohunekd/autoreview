---
kind: changed
---
The MCP endpoint answers a request body that is not a valid JSON-RPC message with HTTP 400 and a JSON-RPC error object instead of HTTP 415, and answers `prompts/list`, `resources/list` and `resources/templates/list` with the JSON-RPC error -32601 (method not found) instead of an empty list, because the server advertises only tools.
