# Connecting cloud providers

In **Settings → Providers**, select **Get [provider] API key**. Sign in to the
provider in the system browser, create an API key, paste it into Gloss, then
select **Save** before **Test saved connection**. A successful connection test
requests model discovery from that provider only; it is
not a guarantee that every listed model can serve a chat. Select the chat model
explicitly. Cloud requests use the selected API provider's terms and billing,
not necessarily the user's chat subscription. The chat composer discloses that
your message and any included notebook context will leave this device.

Google Gemini and Grok are disabled until configured. Their keys are stored
separately in the existing local secret store. That store protects against
casual inspection, not copying the complete local secrets directory.
These providers have fixed official HTTPS endpoints and share the existing
Chat Completions transport. Existing OpenAI/Anthropic and local settings remain
separate and retain their existing endpoint policy.

## OpenAI — Sign in with ChatGPT

Settings → Providers includes **OpenAI — Sign in with ChatGPT** as a separate
provider (`openai-chatgpt`). It is not an API key and cannot use a custom
endpoint. Sign-in opens the system browser, completes PKCE on
`http://127.0.0.1:<ephemeral>/auth/callback`, stores the token record in the
existing local secret store, and enables the provider only after a successful
session. Inference uses `POST https://api.openai.com/v1/responses` with
`store=false` and `stream=true`. The OAuth bearer is never reused as a Chat
Completions API key and never falls back to a paid OpenAI key.

Identity sign-in alone is not enough: chat requires the
`chatgpt.tokens.use.direct` grant. Sign out revokes the refresh token when
possible and clears local tokens while keeping the client registration.
Sampling controls are not sent on this route. A live streamed request with
disposable text still needs the operator's ChatGPT account consent.

## Other account-based OAuth follow-up

A browser link to an API key portal is **not** OAuth, and identity sign-in
alone does not grant inference. Do not ship a fake “Sign in to connect” button.

| Provider | Supported route to validate |
| --- | --- |
| OpenAI | Shipped as `openai-chatgpt` above. |
| Anthropic | [Claude Platform Linked billing](https://platform.claude.com/docs/en/manage-claude/oauth-apps/linked-billing/set-up-your-app) is a beta and requires a registered Console app and backend identity. Identity-only sign-in is not Linked billing. Neither path implies reuse of Claude Code tokens in this transport. |
| Google | [Gemini OAuth quickstart](https://aistudio.google.com/docs/oauth) requires a Google Cloud project with the API enabled and appropriate consent configuration. An ordinary Google identity or Gemini consumer subscription isn't a substitute. |
| xAI | The documented [xAI API](https://docs.x.ai/developers/quickstart) uses API keys. No public general-purpose Grok consumer-login-to-inference flow was verified. |

Build OAuth as separate provider connection modes only when the official
inference contract is available. Before turning on a button, qualify system
browser consent, account/organization binding, secure on-device token storage
for native OAuth, refresh, cancel, revoke/disconnect, and one real streamed
request using disposable text. Test unavailable credentials, expired sessions,
and missing grants without silently falling back to paid API keys. No provider
registration, billing change, or account linking is performed by this patch.
