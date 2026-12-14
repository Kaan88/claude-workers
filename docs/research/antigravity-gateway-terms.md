# Google Antigravity / Gemini CLI Terms & FAQ — Serving `agy` Through `model-gateway`

**Access date:** 2026-12-14

## Verdict

**Prohibited.**

Serving `agy` through `model-gateway` behind an OpenAI- or Anthropic-compatible HTTP API so that external clients or coding harnesses (such as OpenCode, Claude Code, Open WebUI, or SDKs) drive the conversation and tool loop is **prohibited** under Google's current **Google Antigravity Additional Terms of Service** and **Google Antigravity FAQ**.

Specifically:

1. **Direct violation of clause (b) ("raw model proxy for an external agent loop or inference backend").** Even though `model-gateway` runs the unmodified `agy` binary in headless mode (`agy --print=`) rather than extracting OAuth tokens directly, the gateway strips Antigravity's built-in tools and exposes `agy` over HTTP as a model backend whose tool loop is driven by an external client (such as OpenCode). Both the Antigravity Terms of Service and the Antigravity FAQ explicitly carve this out as prohibited, even when invoking `agy -p` in headless mode.
2. **Additional violation of clause (c) if shared across users.** Issuing gateway keys to other people or pooling one personal Google AI subscription across multiple users is separately prohibited ("sharing, pooling, or reselling individual entitlements across multiple users").
3. **Consequence stated by Google:** Suspension of Antigravity access (with an appeal path for re-enablement), isolated from the broader Google account (Gmail, Drive, etc. are not affected per the current terms).
4. **Supported alternatives named by Google:**
   - A **Gemini API key** from Google AI Studio or Vertex AI / Gemini Enterprise Agent Platform; or
   - Signing in directly with a **Google AI Ultra** plan in participating third-party apps (Google's FAQ names OpenCode as a participating app for Google AI Ultra sign-in, independent of Antigravity).

Running `agy -p` as a standalone tool or subagent from another harness (where Antigravity runs its own agentic task) *is* permitted by the same paragraph, which draws the line sharply between "calling Antigravity as a subagent" (allowed) and "repurposing Antigravity as a raw model proxy / inference backend for an external agent loop" (prohibited). `model-gateway` is squarely on the prohibited side of that line.

---

## Verbatim Quotes

### 1. Google Antigravity Additional Terms of Service

- **URL:** `https://antigravity.google/terms`
- **Accessed:** 2026-12-14

> Do not abuse, harm, interfere with, or disrupt the Service. This includes, but is not limited to: (a) using entitlements or credentials (such as OAuth tokens) provided by the Antigravity service directly within third-party software, tools, or services outside the official Antigravity runtime; (b) modifying or bypassing the Antigravity runtime, or repurposing the Antigravity harness to act as a raw model proxy for an external agent loop or inference backend; or (c) sharing, pooling, or reselling individual entitlements across multiple users. However, running the unmodified Antigravity harness through its supported interfaces—such as wrapping it with a third-party user interface (e.g., via agent client protocol), calling it as a tool or subagent from another harness, using the Antigravity CLI in headless mode, or configuring it through supported customization and extension mechanisms (such as custom agents, MCP servers, skills, rules, hooks, plugins, or supported prompt extensions)—is permitted. Violations may result in suspension of your Antigravity access with an appeal path for re-enablement. This will have no impact on your broader Google account.

> If you select a third party or open source model as your main agent model, you will be subject to the terms of that model. For Anthropic specifically, you agree to be bound by its terms and conditions found at https://www.anthropic.com/legal/commercial-terms.

### 2. Google Antigravity FAQ

- **URL:** `https://antigravity.google/docs/faq` (Markdown mirror: `https://antigravity.google/docs/faq.md`)
- **Accessed:** 2026-12-14

#### "Can I use third-party software (such as Hermes, OpenClaw, OpenCode, or Claude Code) with my Antigravity account?"

> A **Google AI Ultra** plan can be used independently of your Antigravity login for Gemini inference in participating third-party apps (such as Hermes, OpenClaw, OpenCode, and others) when signing in with Google. To learn how, refer to using Google AI Ultra plans in participating apps (https://aistudio.google.com/docs/google-ai-plan-in-other-apps). If you don’t have a Google AI Ultra plan, you can subscribe on Google One (https://one.google.com/ai), or connect directly to Gemini models using a Gemini API key (https://aistudio.google.com/apikey) from Google AI Studio or Gemini Enterprise Agent Platform.
>
> Under our Terms of Service, you may not use Antigravity entitlements or credentials (such as OAuth tokens) directly inside third-party software, tools, or services outside the official Antigravity runtime. You also may not modify or bypass the Antigravity runtime, repurpose the Antigravity harness as a raw model proxy for an external agent loop or inference backend, or share, pool, or resell individual entitlements across multiple users.
>
> Running the unmodified Antigravity harness through its supported interfaces is permitted—including wrapping it with a third-party UI (for example, via Agent Client Protocol), calling it as a tool or subagent from another harness, using the Antigravity CLI in headless mode, or configuring it through supported customization and extension mechanisms (such as custom agents, MCP servers, skills, rules, hooks, plugins, or supported prompt extensions).
>
> Violations may result in suspension of your Antigravity access with an appeal path for re-enablement, and have no impact on your broader Google account.

#### "Can I use Antigravity CLI headless mode from another harness or share accounts?"

> Yes, running the unmodified Antigravity CLI in headless mode (`agy -p`)—including calling it as a tool or subagent from another harness—is permitted under our Terms of Service. However, repurposing the Antigravity harness as a raw model proxy for an external agent loop or sharing, pooling, or reselling individual entitlements across multiple users is not permitted.

### 3. Gemini CLI FAQ

- **URL:** `https://raw.githubusercontent.com/google-gemini/gemini-cli/main/docs/resources/faq.md` (published at `https://geminicli.com/docs/faq/`)
- **Accessed:** 2026-12-14

#### "Why can't I use third-party software like Claude Code, OpenClaw, or OpenCode with Gemini CLI?"

> Using third-party software, tools, or services to harvest or piggyback on Gemini CLI's OAuth authentication to access our backend services is a direct violation of our applicable terms and policies. Doing so bypasses our intended authentication and security structures, and such actions may be grounds for immediate suspension or termination of your account. If you would like to use a third-party coding agent with Gemini, the supported and secure method is to use a Vertex AI or Google AI Studio API key.
