# KB administration over MCP

The endpoint is `/api/v1/kbs/<kb_id>/mcp`. Use a personal write token scoped to exactly this KB, with an Admin or Owner account. Send the bearer token over a protected connection. A client must advertise form elicitation, preserve the negotiated MCP session ID for its requests and accept SSE during interactive calls. Ordinary reads return JSON. The existing `remember` tool and automatic Utopia decisions keep their original behavior.

## Trust boundary

The server trusts the **client** to return a real human response. Each administrator needs a personal connection. Do not share an admin token with arbitrary users, expose it in the agent context or give a model access to the raw MCP transport. A custom client with the token can fabricate form replies. A prompt is only guidance.

The tool arguments cannot carry a decision. A write requests a separate form. Option one always leaves the KB unchanged. The server checks the actor and the data again before applying a decision. A recommendation and a reason are required for review and ontology decisions. They are untrusted text.

* A transport cancel keeps a pending request open. Resume by repeating the same tool and arguments, even in a new session. A decline finishes that request. A changed snapshot or expired approval requires a new answer.
* The response stream waits up to 90 seconds. A session lasts up to an hour. A client may offer a different response deadline. The server deadline still applies. Pending approvals default to 24 hours, configured with `UTOPIA_MCP_APPROVAL_TTL_HOURS` (1–168). An OWL preview expires **15 minutes after creation** or on server restart. It lives in one process. Route a session and import preview back to that process.
* Migration 0127 stores the request fingerprint, actor IDs, tool, timestamps, decision label and status. While an operation is running, `expires_at` is the lease deadline. The ledger contains no bearer secret, file bytes or signed URLs. It is separate from the domain audit trail. An accepted operation continues if the client disconnects. Check history and the actual KB before retrying an interrupted operation. A new approval can be requested for an identical operation after 30 minutes without a heartbeat. The history reports an expired running operation as `unknown`. After a prolonged database outage, inspect the target directly even if a response was received. Never retry a write automatically.
* Use `preview_conflict_review` for a dry run of the client interaction. It never writes a decision.

## Library and ontology files

Set `UTOPIA_MCP_FILE_ORIGINS` in the app environment. The default disables downloads. Use comma-separated HTTPS origins without paths or credentials, for example `https://files.example.org,https://storage.example.org`. An explicit `*` allows any public HTTPS origin. Apply the environment to the actual running container.

Use direct HTTPS GET links on port 443. Redirects, private addresses and partial or compressed responses are rejected. The server does not forward the caller's cookies or token. Signed links must still be valid on resume. The server checks file contents before asking for approval. Resuming downloads the files again and binds the form to their hashes. A changed file cannot use the old answer.

1. Use `list_folders` and optionally `create_folder` with `name` and optional `parent_id`. A nested folder is shown as a path in the sources list.
2. Use `upload_document_from_url` with `url`, `filename` and optional `folder_id`. Omit the folder for the KB root. Alternatively provide a single destination and a `files` array with 1–10 objects like `{"filename":"report.pdf","url":"https://files.example.org/report"}`. One form shows all files. The total byte limit is the library limit (100 MiB). Batches report partial success per file. A checksum match returns the existing document without moving it or restoring it from trash.
3. Check `list_documents` and `get_document_status` for processing and graph extraction. Upload success does not imply parsing success. Utopia's normal parsers handle PDF, office documents, text, spreadsheets, structured data, images and audio. Use .html or .htm for HTML. OCR and transcription require configured providers. At most two document batches are held concurrently. Each download has a 120-second timeout.
4. Use `get_ontology` and `preview_ontology_import` before `apply_ontology_import`. OWL/RDFS files must be UTF-8 Turtle or RDF/XML, up to 8 MiB. Accepted suffixes are .ttl, .turtle, .n3, .rdf, .owl and .xml. Inspect the returned plan, including skipped items, then pass only `preview_id` to apply. Import uses the captured bytes and verifies the schema fingerprint. Check `get_ontology_import_history` after a timeout.

## Administration

* Start with `get_review_summary`, then `list_review_items` with a queue, limit and zero-based offset. Pass the returned `queue` and `item_id` to `get_review_item`. A card without choices is informational. Use `request_review_decision` with those identifiers, `recommendation` and `reason`. The user chooses an action and supplies any conditional fields. Use `get_review_history` for the event log and approval ledger, paged independently from page 1.
* Use `list_ontology_proposals` to find section and key. `preview_type_resolution` requires consent because refreshing the index can use embeddings. `request_ontology_decision` accepts a target and recommendation with reason. A proposal target takes `section` and `key`. A refinement target takes `from_type_id`, `to_type_id` and optional `entity_ids`. It approves a persistent rule, even with no entities selected. An `undo_batch` target takes `batch_id` and reverts entity assignments only.
* `run_consistency_check` refreshes violation and defect queues. `reprocess_document` queues processing for one active document. Both require consent. Use `get_job_status` with a returned job_id.

| Queue | Choices besides deferring |
| --- | --- |
| conflicts | Close the old fact, retime the new one, keep both or reject the new one. Use a year, month, day or RFC3339 timestamp as required |
| duplicates | Merge or keep separate |
| pending, lowconf, unconfirmed | Confirm or reject. Stale facts can also be closed on a date |
| mappings, errata | Confirm or reject |
| alignment | Approve a rule, bind a property and direction, assign a class, or decline the corresponding binding |
| violations | Accept, mark the axiom relaxed or retract a listed fact. A derived contradiction can also close the left fact |
| defects | Mark fixed or accept |
| merges, agent | Revert an active merge or answer an eligible agent recommendation |

## Staging checks

Use a disposable KB and a personal token. Verify that a read token, a multi-KB token and an unsupported client cannot call interactive tools. Check a cancellation followed by a resume, an explicit decline, an expired form and a duplicate reply. Verify the resulting graph and history through the UI. Try a short-lived URL, a duplicate document, an ontology preview invalidated by an edit and a real pending conflict. Verify the proxy forwards session headers and streams SSE without buffering. Do not grant access to a shared administrator connection.
