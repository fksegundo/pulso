# Protocolo de controle (`rz-control`)

NDJSON (uma mensagem JSON por linha, UTF-8) sobre um Unix Domain Socket.
Usado pelo `pulso-cli` para falar com o **Pulso Desktop** aberto ou com o
**daemon** (`pulso-cli daemon`), e utilizável direto de Python/Node/Go/shell.

## Socket

Ordem de resolução: `--socket` → `PULSO_SOCKET` → `$XDG_RUNTIME_DIR/pulso/control.sock`
→ `/tmp/pulso-<uid>.sock`. O socket é criado com permissão `0600` (só o dono).
Um segundo servidor no mesmo caminho recusa subir (`AddrInUse`).

## Requisição / resposta

```json
{"id": 1, "cmd": "send_text", "to": "5511999999999", "text": "oi"}
{"id": 1, "ok": true, "data": {"id": "3EB0ABC..."}}
{"id": 2, "ok": false, "error": "jid inválido: xx"}
```

`id` é opcional e devolvido na resposta. `to`/`chat` aceitam JID completo ou
só dígitos (viram `@s.whatsapp.net`).

## Comandos

| `cmd` | Campos | `data` |
|---|---|---|
| `status` | — | `{paired, connected, jid, lid, push_name}` |
| `send_text` | `to`, `text`, `reply_to?` | `{id}` |
| `send_media` | `to`, `path`, `kind?` (`image\|video\|audio\|ptt\|document\|sticker`), `caption?` | `{id}` |
| `react` | `to`, `msg_id`, `emoji` | `{id}` |
| `edit` | `to`, `msg_id`, `text` | `{id}` |
| `revoke` | `to`, `msg_id` | `{id}` |
| `list_chats` | `limit?`, `unread?`, `filter?` | lista de chats |
| `list_messages` | `chat`, `limit?` | lista de mensagens |
| `search` | `query`, `limit?` | lista de mensagens (FTS5) |
| `create_group` | `subject`, `members[]` | `{group}` |
| `group_members` | `group` | lista de JIDs |
| `backfill` | `chat` | `{requested}` |
| `subscribe` | `chat?`, `events[]?` | ver abaixo |
| `shutdown` | — | só no daemon |
| `debug_download` | `msg_id` | `{path}` |
| `debug_probe` | `jids[]` | `[{jid, identity}]` (hex da identidade servida) |
| `debug_tctoken` | `jid` | `{requested}` |

`path` em `send_media` é lido **pelo processo servidor**, então use caminho absoluto.

## Eventos (`subscribe`)

Após `{"cmd":"subscribe"}` o servidor responde `{"ok":true,...}` e passa a
emitir uma linha por evento até a conexão fechar:

```json
{"event":"message","chat":"5511...@s.whatsapp.net","sender":"...","id":"3EB0..","timestamp":1766950000,"from_me":false,"text":"oi","type":"text"}
```

Tipos: `message`, `receipt`, `presence`, `reaction`, `message_edited`,
`message_revoked`, `qr`, `pair_success`, `pair_error`, `connected`,
`disconnected`, `logged_out`, `undecryptable`, `history_sync`, `media_ready`,
`avatar_ready`, `stream_error`, `retry_request`, `appstate_synced`,
`offline_sync_preview`, `offline_sync_completed`. Se o consumidor atrasar,
recebe `{"event":"lagged","missed":N}`.

## Exemplo em shell

```bash
echo '{"cmd":"status"}' | socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/pulso/control.sock
```

> Segurança: conteúdo de mensagens trafega neste socket; a permissão 0600 é a
> fronteira de confiança. Não exponha o socket por rede sem autenticação.
