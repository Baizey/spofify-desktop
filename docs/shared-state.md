# Shared state on desktop

Desktop, Mobile and Go upgrade in lockstep. Desktop and Go use v3 playback JSON on the account WebSocket, without a `Sec-WebSocket-Protocol` header. The session cookie authenticates a same-origin ticket request; the single-use ticket admits the socket in the first JSON frame. There is no legacy playback fallback.

| State | Authority |
| --- | --- |
| Search results, album/artist details, media, artwork, lyrics and offline manifests | Direct authenticated HTTP requests. Search uses the server index, not an eager catalog snapshot. |
| Queue, desired cursor, shuffle, repeat, selected output, connected devices | The account socket's confirmed snapshot and ordered intent updates. Initiators reproject pending choices locally; only the owning device executes audio and reports measured playback. |
| Playlist summaries, scoped playlist contents, recent history | Personal snapshot and changes on the same socket; durable last-good projections render first. A successful snapshot is complete even at 100 playlists; omission invalidates the saved normal playlist. A playlist detail is assembled by token and offset; the scoped `missing` reply retires the current admitted read without closing the socket. Mutation targets are stable playlist/entry identities. |
| Playlist artwork | `artworkRevision` on each personal summary is independent of the playlist revision and row token. Zero uses bundled art without a request. For nonzero revisions, authenticated `GET /api/me/playlists/{id}/artwork/{artworkRevision}/{cover\|banner}` returns PNG or 204. Desktop caches each variant, including explicit absence, per server and account. A 404 is not a cached absence. |
| Offline queue and downloaded files | This computer can play independently while disconnected. A continuing shared output can rejoin at its measured position. Private queues, offline commands and history stay local. |

A successful local write does not prove acceptance or settlement. Terminal playback results carry a revision watermark. Pending commands are never replayed across bindings. Owners refresh every two seconds. Local audio can continue when the ten-second server lease expires.

A reserved lease alone is not a selected output. The picker requires a connected, playable roster entry for the owner. Losing that entry drops playback evidence but retains measured progress, not an extrapolated position. Desktop does not select itself or start on loss. An explicit Play, Resume or exact queue Jump can recover on its issuer before expiry; only the server's grant authorizes that start. A failed but still reachable output remains selected. The dock offers Resume instead of Pause, and captures the displayed action before processing later roster changes.

An unchanged snapshot can omit an expired observation. Keep the last measurement for that cursor and binding without restoring Playing or assuming a successful start. Project a sent Resume immediately, even over an expired Playing sample. A queued Pause can still cancel a pending start after the output leaves. Exhausting the media read budget on a live owner reports failed execution, not indefinite buffering or proof that the recording is missing.

After an unexpected disconnect, an output still playing the shared queue sends its last confirmed `reattachBasis` and measured `returnCursor` without a local queue. The server decides whether an automatic fallback can yield to that device. The opening snapshot confirms the owner and cursor together, preserving the running decoder. Only a new visit during the handshake needs `reconcileClaim`. Another device's explicit claim takes priority. Work offline, a private queue or a local transport edit cancels the return.

The on-wire contract is in the server's `docs/playback-sync-v3.md`. [Interoperability review](account-protocol-review.md) records historical v1 findings, not the current wire.
