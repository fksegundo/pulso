# Rustzap — guia para agentes

Cliente nativo de WhatsApp para Linux, em Rust + Slint, com implementação
própria do protocolo do WhatsApp Web.

## Contexto essencial

- O protocolo de referência é o do WhatsApp Web (modo multi-dispositivo).
  Implementações de referência por ordem de fidelidade: o próprio WhatsApp
  Web, depois `whatsmeow` (Go) e `Baileys` (TypeScript) como segunda opinião.
  A lib `whatsapp-rust` (MIT) pode ser lida como referência e usada
  **somente em testes** de interoperabilidade — nunca como dependência do
  binário. Cópias locais para leitura: `~/Documentos/Codigos/reference/`.
- Não copiar código de licença incompatível. `libsignal` (Signal) é AGPL —
  não copiar sem análise explícita. whatsapp-rust implementa o Signal
  Protocol por conta própria em MIT; usar como referência com atribuição.
- Cliente não oficial: contas podem ser banidas. **Testes contra servidores
  reais somente com número secundário.**

## Layout

| Crate | Responsabilidade |
|---|---|
| `crates/rz-binary` | JIDs, nós e codificação binária (token-map, strings, ints) |
| `crates/rz-noise` | Handshake Noise e framing cifrado |
| `crates/rz-signal` | X3DH, Double Ratchet, sender keys |
| `crates/rz-proto` | Tipos protobuf (prost) |
| `crates/rz-client` | Conexão, pareamento, envio, recebimento, sincronização, mídia |
| `crates/rz-store` | SQLite: chaves, conversas, busca FTS5 |
| `crates/rz-app` | Slint, tray, notificações e atalhos |

## Regras de arquitetura

- `rz-binary`, `rz-noise`, `rz-signal`, `rz-proto` são **sans-io**: nada de
  sockets, timers ou relógio de sistema dentro deles. Testes determinísticos.
- O estado Signal deve ser persistido **antes** de publicar ciphertext ou
  confirmar recebimento.
- Chaves e conteúdo de mensagens nunca aparecem em logs.
- Erros: `thiserror` em crates de biblioteca, `anyhow` apenas na aplicação.
- Sem `.unwrap()`/`.expect()` fora de testes (deny no clippy workspace).

## Verificação

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

A primeira compilação do Slint demora; depois é incremental.

## Convenções de commit

Commits em português, foco no porquê. Não comitar credenciais, sessões ou
bancos com dados reais.

## Armadilhas do protocolo (aprendidas em produção)

- **Acks copiam endereçamento verbatim**: `class` é a TAG do nó original
  ("message", "notification", "receipt"), `to` é o `from` original COM o
  sufixo de device, e `participant`/`recipient` são copiados crus. Qualquer
  reescrita (to_non_ad, inventar class) faz o servidor reentregar tudo a
  cada login. Ver `sendAck` no receipt.go do whatsmeow.
- **Ack de nó não-message copia o `type` também**: o servidor casa por
  (class, id, type). Recibos `peer_msg` sem type no ack eram reentregues
  a cada 60-75s indefinidamente (whatsmeow receipt.go:177).
- **Ack ≠ receipt**: ack é transporte (servidor para de reentregar);
  `<receipt>` pós-descriptografia é aplicação — é ele que faz o ✓✓ de
  entrega aparecer nos aparelhos do remetente. Mensagens nossas (cópias
  DSM) levam `type="sender"`; peer messages `type="peer_msg"`.
- **Ordem canônica do unwrap**: peel de `device_sent_message` ANTES de
  checar SKDM/protocolo; peel de `edited_message` expõe edições (o
  protocolo da edição vem dentro); `ephemeral`/`view_once` são camadas
  externas do conteúdo. Ver processProtocolParts + UnwrapRaw no whatsmeow.
- **Conversas são sempre a forma sem device** (`to_non_ad`) — mensagens do
  mesmo contato chegam de vários devices dele.
- **Sender keys de grupo são guardadas sob a identidade de criptografia
  LID** do remetente — a mesma identidade tem que ser usada no
  armazenamento do SKDM e na descriptografia, senão nunca se encontram.
- **participant_pn/participant_lid e sender_pn/sender_lid**: os pares
  PN↔LID vêm nesses atributos; o device do alt é herdado do remetente.
- **mediatype nos enc** (image/ptt/sticker/...) — sem ele o receptor não
  renderiza mídia inline. Em grupos vai no skmsg; em DM nos enc do fanout.
- **usync precisa de atributos** (`sid`, `mode`, `last`, `index`,
  `context`) — pelado o servidor descarta em silêncio. E o nó `<lid/>`
  na query é o que devolve os mapeamentos PN→LID.
- **fetch de prekey por PN morre com 400** — sempre converter para LID
  antes (o protocolo migrou; PN só no cadastro inicial).
- **QR de pareamento**: clientType é número ("9" = web consistente com
  plataforma WEB no client payload); refs novos chegam na mesma conexão,
  NÃO rotacionar a sessão (mata o pareamento no meio).
- **Duplicatas de ratchet são irrecuperáveis**: a cadeia avança uma vez;
  reentregas depois disso falham sempre. Não insistir — pedir retry.
- **Appstate**: requisição de chaves por peer message fanout (categoria
  peer, type peer_msg) funciona — o telefone responde em minutos, às vezes
  só quando acorda. Retry persistente. Bytes crus da chave no HKDF, não o
  protobuf serializado. Versões só avançam quando todas as mutações
  aplicam — senão chaves ausentes se perdem para sempre.

## Operação

- **Nunca dois processos na mesma conta/db** — um chuta a sessão do outro
  e o ratchet corrompe. O app agora trava sozinho via flock em
  `<db>.lock` (o kernel solta mesmo com kill -9). Matar por PID exato
  (pkill -f mata o próprio shell porque a string aparece na linha de
  comando dele) e VERIFICAR a morte com pgrep antes de operar.
- **Nunca deletar `<db>.lock` com instância viva** — o flock é do inode,
  não do path: apagar o arquivo não solta a trava do processo, e a
  próxima instância cria inode novo e passa direto (incidente real:
  duas instâncias conectaram na mesma conta e o servidor derrubou com
  stream:error).
- **SQLite em WAL: copiar só o `.db` perde tudo** — os dados ficam no
  `-wal`. Para backup/migração usar `sqlite3 X ".backup Y"` com o app
  parado, ou copiar db+wal+shm juntos. Incidente real: a migração de
  /tmp levou um db pelado de 176KB enquanto o WAL de 2.8MB tinha tudo.
- Log em `/tmp/rz-app.log`; launcher `run.sh`.
- Edições python-based com replace falham silenciosamente — preferir a
  ferramenta de edit e sempre verificar com grep depois.

## Lições da validação ao vivo (madrugada 27/12)

- **Envenenamento de sessão é real e trava conversas**: sessões com
  identidade errada (ex: device-0 de um contato com a identidade do nosso
  próprio telefone) fazem TODA descriptografia falhar com "identidade
  mudou". Diagnóstico: `probe <jid:device@lid>` no socket compara a
  identidade servida com a armazenada. Cura: auto-trust implementado
  (limpa e re-tenta com a identidade do wire) — igual whatsmeow.
- **Números BR antigos existem sem o nono dígito**: o servidor NÃO
  normaliza. `send` consulta as duas formas no usync e retargeta para a
  canônica automaticamente.
- **Backfill ON_DEMAND funciona**: request type 3 (HISTORY_SYNC_ON_DEMAND)
  dentro de protocol message tipo 16; resposta chega como HistorySync
  comum. Leva `push_priority=high_force` + `privacy_sensitive=1` — sem
  isso o telefone em doze não processa (whatsmeow send.go). Exige
  mensagem âncora no chat — conversas zeradas não têm como ancorar.
  O histórico inicial completo só vem no pareamento.
- **Descriptografia de entrada validada** com peer messages do telefone
  primário (keyshare + backfill responses passam por decrypt_dm).
- **Socket de controle** `/tmp/rz-control.sock`: send/image/react/edit/
  revoke/probe/backfill/mkgroup — interface de scripting e testes E2E.
- **JID pelado sem @**: dígitos puros viram user de s.whatsapp.net
  (número digitado); o resto é servidor. Antes número pelado parseava
  como servidor e o envio morria no usync silenciosamente.
- **Grupos validados em produção**: criação via IQ w:g2 `<create>`
  (id vem no attr `id`, não `jid`); envio com sender keys — nome da
  key inclui o device do LID próprio; fanout com SKDM nos participants
  e phash v2; persistência otimista igual DM.


## Lições da madrugada 27/12 — parte 2 (UX e mídia)

- **A cópia DSM nunca volta para o device emissor** — reação/edição/
  revogação/reply próprios precisam de atualização otimista local ou
  parecem não funcionar na UI. Mesmo motivo da persistência otimista
  de texto.
- **Anotações não são bolhas**: reaction/protocol_message no envio viram
  linha type='hidden' (raw guardado para retry) — filtradas no SELECT.
- **ffmpeg/ffprobe/ffplay são dependências opcionais de mídia**:
  thumbnails de vídeo, transcode webp→png de stickers, playback de
  áudio. Tudo degrada graciosamente sem eles.
- **Vídeo como documento não roda inline no telefone** — video_message
  exige jpegThumbnail+width+height+seconds+mediaKeyTimestamp.
- **Stickers webp não decodificam no Slint** — transcodificar para png.
- **sqlite3 manual grava TEXT; kv_get lia BLOB estrito** — edições
  manuais do banco quebravam leituras; kv_get agora tolera ambos.
- **Sempre rebuild o BINÁRIO (rz-app), não só a lib** — testar com
  instância de build velho produz diagnósticos fantasmas. Verificar
  com `ls -la target/debug/rz-app` vs hora do build.
- **Presence subscribe**: abrir conversa envia `<presence type=subscribe>`
  — sem isso o servidor não manda online/digitando do contato. TC token
  não implementado (whatsmeow indica que funciona sem para contatos ativos).
- **presence usa attr type** (available/unavailable); chatstate usa filho
  (composing/paused) com media=audio para gravação.


## Lições de 27/12 — entrega de DM (causa raiz)

- **Stanza com qualquer `pkmsg` precisa de `<device-identity>`** (bytes
  de `device.account`, irmão de `<participants>`). Sem ele o servidor dá
  ack normal e descarta a stanza INTEIRA — nenhum device recebe, nem os
  nossos, sem erro e sem retry. Grupos já incluíam; DM, peer e reenvio
  não. Um único device com sessão pendente (ex.: WhatsApp Web do contato
  offline) bastava para matar todas as DMs.
- **Server ack não prova entrega.** Prova é `<receipt>` sem type vindo do
  contato (delivered) e `type=sender` vindo do nosso telefone.
- **Retry receipt 1:1** (`resend_to_device`): reenviar só para o device
  que pediu, `<enc count=N>` direto na stanza, `device_fanout=false`,
  `t` do retry, sessão recriada pelas `<keys>` do receipt (ou prekeys do
  servidor se count>=2). Cópia para device nosso vai embrulhada em DSM.
- **Devices próprios vêm como LID no fanout** — o skip do próprio device
  compara user PN *ou* LID.
- **NCT salt/cstoken**: vive em `regular_high` (não `regular_low`) e no
  campo 19 do history sync; a conta de teste não tem salt. tctoken chega
  por notification `privacy_token`. Nenhum dos dois era o bloqueio.
- **Fonte de verdade do protocolo**: whatspec (`/tmp/whatspec-ir`,
  `whatspec restore --from-lock generated/bundles.lock.json --out DIR`)
  dá os bundles JS originais do WhatsApp Web; módulo do envio é
  `WAWebSendMsgCreateFanoutStanza`.
- `cargo clippy --workspace` tem 4 erros antigos (expect/unwrap em
  build.rs e testes) — não são regressão.
