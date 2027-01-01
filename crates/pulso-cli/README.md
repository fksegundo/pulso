# pulso-cli

Controle o Pulso (cliente WhatsApp nativo para Linux) pela linha de comando —
pensado para scripts, agentes locais e integrações.

## Dois modos

1. **Controlar o Pulso Desktop aberto** — nada a configurar; o desktop expõe
   o socket de controle automaticamente.
2. **Daemon headless** — `pulso-cli daemon` mantém a sessão sem interface
   (servidores, containers, WSL).

> ⚠️ **Nunca dois processos na mesma conta/banco.** O banco é protegido por
> `flock`; o daemon usa por padrão `~/.local/share/pulso-cli/pulso-cli.db`
> (separado do desktop). Use contas/números diferentes ou rode só um dos modos.
> Cliente não oficial: use um **número secundário** para testes.

## Instalação

Baixe `pulso-cli-<versão>-linux-x86_64.tar.gz` nas
[releases](https://github.com/fksegundo/pulso/releases) (tags `cli-v*`) ou:

```bash
cargo install --git https://github.com/fksegundo/pulso pulso-cli
```

## Quickstart (daemon)

```bash
pulso-cli daemon            # mostra o QR no terminal na primeira vez
pulso-cli status
pulso-cli send 5511999999999 "olá do terminal"
pulso-cli listen --json     # eventos em tempo real (NDJSON)
```

## Multi-conta e Telegram

O daemon gerencia várias contas simultâneas de WhatsApp e Telegram:

```bash
pulso-cli account add whatsapp "pessoal"
pulso-cli account add telegram "trabalho" --tg-api-id 12345 --tg-api-hash abcdef
pulso-cli account list
pulso-cli account login trabalho     # interativo: QR, telefone+código+2FA ou bot token
pulso-cli -a trabalho send @fulano "oi"     # ou PULSO_ACCOUNT=trabalho
pulso-cli chats --all                # caixa unificada com badges WA/TG
pulso-cli forward <ID> --to <chat> --to-account pessoal   # cross-plataforma!
```

Credenciais de API do Telegram (`api_id`/`api_hash` de
[my.telegram.org](https://my.telegram.org)) também podem vir das variáveis
`PULSO_TG_API_ID` / `PULSO_TG_API_HASH`.

## Opções globais

| Opção | Descrição |
|---|---|
| `--socket <path>` / `PULSO_SOCKET` | Socket de controle alvo |
| `-a, --account <conta>` / `PULSO_ACCOUNT` | Conta alvo por id ou apelido |
| `--all` | Agrega todas as contas em `chats`, `search` e `listen` |
| `--json` | Saída JSON (scripts/agentes) |

## Comandos

| Comando | Descrição |
|---|---|
| `daemon [--db PATH]` | Sessão headless + servidor de controle |
| `status` | Pareado/conectado/JID |
| `send <to> <texto> [--reply ID]` | Texto (ou resposta citada) |
| `send-media <to> <arquivo> [--kind K] [--caption T]` | Imagem, vídeo, áudio, ptt, documento, sticker |
| `react <to> <msg_id> <emoji>` | Reação |
| `edit <to> <msg_id> <texto>` | Edita mensagem sua |
| `revoke <to> <msg_id>` | Apaga para todos |
| `chats [--limit N] [--unread] [--filter T]` | Conversas |
| `messages <chat> [--limit N]` | Histórico local |
| `search <query> [--limit N]` | Busca full-text |
| `listen [--chat JID] [--events a,b]` | Stream NDJSON de eventos |
| `backfill <chat>` | Pede histórico antigo ao telefone |
| `group create <assunto> <jid,jid>` / `group members <jid>` | Grupos |
| `stop` | Encerra o daemon |

`<to>` aceita JID completo ou só dígitos do número (com DDI).

## Receitas

```bash
# último texto recebido
pulso-cli listen --events message --json | jq -r 'select(.from_me==false) | .text'

# chats com não lidas
pulso-cli chats --unread --json | jq -r '.[].jid'

# agente local reagindo a mensagens
pulso-cli listen --events message --json | while read -r ev; do
  chat=$(jq -r .chat <<<"$ev"); pulso-cli send "$chat" "recebido ✔"
done
```

Códigos de saída: `0` sucesso, `1` erro (mensagem em stderr; com `--json`,
`{"ok":false,"error":"..."}` no stdout).

Protocolo de baixo nível: [`crates/rz-control/PROTOCOL.md`](../rz-control/PROTOCOL.md).
