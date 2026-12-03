# Text and chat providers Comms offers

Each file here is a channel description the platform's messages take (`{kind, name, label, description}`), copied into
`packages/comms/package.yaml` (`message_channels:`) by `scripts/ship_channels.py`. A workspace's administrator takes one
up in Administration, Messaging: it is installed switched off and without secrets; they give its secrets and turn it on.
No provider is named in Comms' code. Callbacks reach the platform at the channel's inbound address
(`/api/messages/inbound/{channel}`).

| File | Secrets to give | Set up at the provider | Callbacks proven by | Not verified against the real service |
|---|---|---|---|---|
| `twilio_sms.json` | `account_sid`, `auth_token`, `messaging_service_sid`, `inbound_token` | A Messaging Service; its incoming address = the inbound address with `?token={inbound_token}` | the token in the address (Twilio's signature over the URL and sorted parameters cannot be described) | prices (an estimate is shown) |
| `twilio_whatsapp.json` | as SMS, and `whatsapp_number` | An approved WhatsApp sender and Content templates (their `ContentSid` is the template name) | the token | template variables' numbering |
| `meta_whatsapp.json` | `phone_number_id`, `access_token`, `app_secret`, `verify_token` | The app's webhook = the inbound address, verify token = `verify_token`; subscribe to `messages` | `X-Hub-Signature-256` with `app_secret`; the GET handshake | reports and replies in one call (both are read) |
| `vonage_sms.json` | `api_key`, `api_secret`, `sender`, `inbound_token` | An application whose status and inbound addresses are the inbound address with `?token=` | the token (Vonage's signed JWT cannot be described) | |
| `plivo_sms.json` | `auth_id`, `auth_token`, `sender`, `inbound_token` | The number's application message address = the inbound address with `?token=` | the token (V3 signatures with a nonce cannot be described) | currency (from the description's price) |
| `telnyx_sms.json` | `api_key`, `sender`, `inbound_token` | A messaging profile whose webhook is the inbound address with `?token=` | the token (Ed25519 signatures cannot be described) | |

STOP and START words follow each provider's documented keywords. A chat app's rule that free text goes only within a day
of the person's last message is the provider's: its refusal is recorded on the send with its words.

Proving each against its sandbox (a real account, a number, a WhatsApp sender) is the owner's: until then
`tests/channels_it.rs` proves each description against a stand-in of the provider's shape.
