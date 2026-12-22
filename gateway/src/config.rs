//! Flags, the config file, environment and the rules for where the gateway may listen.

use std::ffi::OsString;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::auth::ClientIpHeader;
use crate::secret::Secret;

/// The models every gateway offers; `--model` adds more.
pub const BUILTIN_MODELS: [&str; 5] = ["default", "haiku", "sonnet", "opus", "fable"];

/// The effort levels the CLI takes (`claude --effort`); nothing else reaches its command line.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Most keys one key file may hold.
pub const MAX_KEYS: usize = 16;

/// Largest config file that is read.
const MAX_CONFIG: u64 = 64 * 1024;

pub const HELP: &str = "\
model-gateway: the Claude Code CLI, and beside it OpenAI's Codex CLI and Google's Antigravity CLI
(`agy`), behind the OpenAI (chat completions, Responses, legacy completions) and the Anthropic
Messages protocols, for any client or harness that speaks one of them.

USAGE
    model-gateway [OPTIONS]                serve
    model-gateway keygen                   print a fresh random key (for a --key-file)
    model-gateway systemd-unit [OPTIONS]   print a systemd user unit that serves with them
    model-gateway systemd-unit --limits-in <file> [OPTIONS]
                                           the same, with the limits written into <file> and
                                           read from it (--config) instead of flags: a limit a
                                           panel changes and saves then lasts after a restart
    model-gateway gateway-conf [--write <file>] [OPTIONS]
                                           the limits among OPTIONS as config file lines; with
                                           --write merged into <file>, and the options to serve
                                           with instead (see gateway/docs/gateway.md, Limits that
                                           outlast a restart)
    model-gateway check [OPTIONS]          check the options and print the config they make
    model-gateway web --listen <address:port> [--listen-any] [--allow-host <name>]
                      [--session-idle <secs>] [--session-max <secs>]
                                           the operator's panel in a browser, on the LAN (plain
                                           http): overview, runs, keys, usage, access (public
                                           switch, recent visitors, the lists at Cloudflare,
                                           Cloudflare Access), log, settings. A process of its
                                           own, beside the gateway. --listen is one loopback or
                                           private address; every address or a public one only
                                           with --listen-any. It refuses whatever comes through
                                           Cloudflare. --allow-host names a name that your own,
                                           trusted DNS resolves, never a .local (mDNS) or LLMNR
                                           name. Plain http: the password, the session cookie and
                                           new keys cross the LAN in clear; stricter is --listen
                                           127.0.0.1:<port> and ssh -L. Takes the options of
                                           status and the Cloudflare ones.
    model-gateway web password             set the panel's password (asked on the terminal, or one
                                           line on standard input; kept as an Argon2id hash in
                                           web-password beside operator.conf)
    model-gateway web systemd-unit --listen <address:port> [options]
                                           print a systemd user unit that runs the panel
    model-gateway status [--state-dir <dir>] [--json]
    model-gateway usage [--state-dir <dir>] [--days <n>] [--json]
    model-gateway public [status | on | off [--cancel]] [--state-dir <dir>]
                                           the tunnel switch: whether requests that come through
                                           a --trusted-proxy (the tunnel) are let in. Off refuses
                                           them all with 503; the LAN and this machine are not
                                           touched, nor the tunnel itself. --cancel also ends the
                                           runs that came in through it. Kept across restarts.
    model-gateway keys new <label> [--expires <days>] [--max-runs <n>] [--models a,b]
                                           [--routes chat,responses,completions,messages]
                                           [--claude-mode inherit|cli|json]
    model-gateway keys set <label|id> [--max-runs <n|default>] [--models <a,b|all>]
                                           [--routes <r,s|all>] [--expires <days|never>]
                                           [--claude-mode inherit|cli|json]
                                           changes a key's own limits; what is not given stays.
                                           From its next request on (runs keep theirs)
    model-gateway keys list | revoke <label|id> | rotate <label|id> [--expires <days>] | prune
                                           [--keys <path>]   (prune removes the revoked keys)
                                           The keys and usage commands work on the files when the
                                           gateway is not running; a running gateway picks up a
                                           changed keys file within seconds. A key without
                                           --max-runs may have half of the gateway's --max-runs
                                           at once (at least 1). A key is kweb_<id>_<secret>.
    model-gateway limits [--json] | set <name> <value> [--save] [--yes] | save [--yes]
                                           the running gateway's limits; set changes a live one
                                           (runs in progress keep theirs); --save and save write
                                           the live limits into its --config file, to last
    model-gateway recent [--json]          the client addresses of the last public requests
                                           (kept in memory only; gone at a restart)
    model-gateway blocked [--json]         the addresses blocked at Cloudflare for the gateway's
                                           hostname, read from Cloudflare
    model-gateway block <address> [--yes] [--overwrite]
    model-gateway unblock <address> [--yes]
                                           block or unblock an IPv4 or IPv6 address or a CIDR at
                                           Cloudflare: one rule of the gateway's own among the
                                           zone's custom rules; no other rule is touched. They
                                           say what will change and ask; --yes does not ask.
                                           They need --cloudflare-zone <zone id>,
                                           --cloudflare-host <public hostname> and
                                           --cloudflare-token-file <file> (or the variable
                                           MODEL_GATEWAY_CF_TOKEN); the call is made from this
                                           machine with the system's curl.
    model-gateway allowed [--json]         the gateway's allow list at Cloudflare
    model-gateway allow <address> [--yes] [--overwrite]
    model-gateway disallow <address> [--yes]
                                           a second rule of the gateway's own: once it holds an
                                           address, every address not on it is refused at
                                           Cloudflare for the hostname, whatever Cloudflare Access
                                           says (custom rules run before Access). The two rules
                                           never touch each other or any other rule.
    model-gateway access [--json]          the Cloudflare Access applications of the hostname,
                                           their policies, and the account's reusable policies
    model-gateway access policies <name|id>... [--app <name|id>] [--yes]
                                           give the hostname's Access application exactly these
                                           reusable policies, in this order. Only its list of
                                           policies is written, after it is saved to a backup
                                           file beside operator.conf; it says what will change
                                           and asks. They need --cloudflare-account <account id>
                                           beside the options above.
    Options of web, status, usage, keys, public and recent:
      --remote <[user@]host>               the gateway on another machine, through ssh (key
                                           authentication; it never asks). Nothing is opened to
                                           the network: ssh runs `model-gateway admin-stdio`
                                           there, which relays the admin channel.
      --remote-command <path>              the gateway's program on the far side when it is not
                                           on the PATH of a non-login ssh command, for example
                                           ~/.local/bin/model-gateway
      --remote-state-dir <dir>             the far gateway's state directory
      --ssh-option <Name=value>            passed to ssh as -o (repeatable)
      --ssh-program <path>                 another ssh than `ssh`
      --local                              this machine's gateway, whatever the config file says
      --config <file>                      the operator's config file [default: operator.conf
                                           beside the keys file, when it is there]: these
                                           options and the Cloudflare ones (cloudflare-zone,
                                           cloudflare-host, cloudflare-token-file,
                                           cloudflare-account), one `name = value` per line
    model-gateway admin-stdio [--state-dir <dir>]
                                           the far end of --remote: relays the admin channel on
                                           standard input and output; not run from a terminal
    model-gateway migrate [--apply] [--force]
                                           move an installation made under the old name
                                           (kweb-bridge) to this one: the config and state
                                           folders and the systemd user unit. Without --apply it
                                           only prints what it would do. See README.md.

A client is set to an OpenAI-compatible or an Anthropic service with the address
http://<host>:<port>/v1 (an Anthropic SDK takes it without the /v1) and the key.

Every request runs `claude -p` with all built-in tools off, no settings, no session, in an empty
temporary directory, with the conversation on standard input (as plain text, or as one
stream-json user message when it holds images). When a request offers tools, the
gateway itself is the run's only MCP server (on a separate loopback-only port): the model's tool
calls go back to the client as tool calls and the run waits for the client's results.
Nothing of a request or an answer is ever logged.

With --codex and --codex-model, a request for one of those models runs `codex exec` instead:
a read-only sandbox that never asks, web search and every feature that reaches the machine or
the network off, your Codex config and rules not read, no session kept, the same empty
directory, the conversation on standard input, and the same tool endpoint. Codex has no single
switch that takes every built-in tool away; README.md says what was checked, and with which
version. Images its model generates come back in the answer.

With --agy-model (and optional --agy <path>, default `agy`), a request for one of those models
runs `agy --print= --output-format stream-json --input-format stream-json` instead: in the same
empty directory with a per-run custom agent (`excludeDefaultComponents: true`, `tools: []`) and
strict session `--settings` denying every built-in file, shell, URL and browser action, the
conversation on standard input, and the same tool endpoint via `.agents/mcp_config.json`. See
gateway/docs/gateway.md for what was verified and for Google's Terms of Service notes.

ROUTES
    POST /v1/chat/completions   OpenAI chat completions (stream or whole, tools, usage, images,
                                max_tokens, stop, response_format JSON)
    POST /v1/messages           Anthropic Messages (stream or whole, tools, usage, images,
                                max_tokens, stop_sequences, tool_choice); request-id header
    POST /v1/messages/count_tokens
                                an estimate of the input tokens (about 4 characters a token;
                                marked by the header model-gateway-token-count: estimate);
                                runs nothing
    POST /v1/responses          OpenAI Responses (stream or whole, function tools, images,
                                instructions, max_output_tokens, text.format JSON); keeps no
                                state: previous_response_id and background are refused
    POST /v1/completions        legacy completions (one prompt, n = 1, stream or whole,
                                max_tokens, stop, suffix); no tools
    POST /v1/complete           legacy Anthropic Text Completions (Human/Assistant transcript,
                                stream or whole); named keys use the messages scope
    POST /v1/images/generations  generate images with Codex (n = 1 to 4), with exact sizing and
                                PNG, JPEG or WebP output; named keys use the chat scope
    POST /v1/images/edits       edit multipart or inline JSON images with Codex
    POST /v1/images/variations  make variations of one multipart image with Codex
    GET  /v1/models[/<id>]      the models offered (read by both kinds of client); pages
                                with limit, after_id, before_id (20 a page for a request with
                                anthropic-version or x-api-key, otherwise all)
    GET  /health                204, no body, no key needed
    GET  /healthz               200 \"ok\", no key needed
    GET  /, /v1, /api/hello     200 \"ok\", no key needed (connectivity checks)
    The /v1 routes also answer without the /v1 prefix; HEAD works wherever GET does.
    Embeddings, audio, moderations, realtime, files and batches return 501 after the key check.
    Errors say x-should-retry: true or false; a 429 also retry-after: 1.

Images are taken inline (data:image/...;base64, URLs or base64 sources) or as multipart uploads on
the Images API. PNG, JPEG, GIF and WebP are accepted. The gateway never fetches an image URL.
Audio and documents are refused. Sampling settings
(temperature, top_p, seed, ...) are accepted and not used. See README.md for the whole list.

OPTIONS
    --host <ip>                 address to listen on [default: 127.0.0.1]. A loopback address
                                needs no key. A private address (10/8, 172.16/12, 192.168/16,
                                fc00::/7, fe80::/10), e.g. a WireGuard one, needs a key. Any
                                other address needs a key and --allow-public.
    --port <n>                  port for the client [default: 18090]
    --mcp-port <n>              loopback port of the gateway's own MCP endpoint [default: 0,
                                any]
    --allow-public              allow a non-private --host (a key is still required)
    --trusted-proxy <ip>        a proxy in front of the gateway (repeatable, for example
                                127.0.0.1 for Caddy, tailscale serve or cloudflared on the same
                                machine): for requests from it, the lockout counts the client it
                                names in --client-ip-header instead of the proxy. Never read from
                                any other peer.
    --client-ip-header <name>   x-forwarded-for (the rightmost address that is not a trusted
                                proxy) or cf-connecting-ip (cloudflared) [default:
                                x-forwarded-for]
    --cors-origin <origin>      let a web page from this origin call the gateway (repeatable):
                                scheme://host[:port], or * for any page. Off by default: no
                                CORS headers, and a preflight is an ordinary (refused) request.
                                The key is still needed on every real request.
    --keys <path>               named keys, made with `model-gateway keys new`, kept hashed in
                                this file and read again when it changes (no restart; runs go on).
                                Works beside --key-file. With it a key is always required.
    --state-dir <dir>           the usage history and the admin channel [default:
                                ~/.local/state/model-gateway, %LOCALAPPDATA%\\model-gateway].
                                One gateway per directory: a second one refuses to start. On
                                Unix it must be yours and closed to others (mode 700).
    --key-file <path>           file holding the key the client must send (as a bearer token or as
                                x-api-key), or several keys, one per line (at most 16; empty
                                lines and lines starting with # are skipped). On Unix it must
                                not be readable by group or others (chmod 600). A single key can
                                also come from the environment variable MODEL_GATEWAY_KEY. A key
                                is never accepted on the command line or in the config file.
    --config <path>             read options from this file first: one `name = value` per line,
                                the long option names without the dashes (for example
                                `host = 192.168.1.3`, `model = claude-haiku-5-5`,
                                `allow-public = true`); # starts a comment line. Options on the
                                command line come after the file's and win.
    --claude <path>             the Claude CLI to run [default: claude]
    --claude-mode <json|cli>    json: print mode (default); cli: isolated interactive terminal
                                for text using the CLI login or explicit credentials; images and
                                terminal-sensitive input use json. Temporary transcripts on disk.
    --codex <path>              the Codex CLI to run for the --codex-model models [default:
                                none, and no Codex model is offered]
    --codex-model <id>          a model the Codex CLI serves (repeatable), for example
                                gpt-6.2-sol: offered beside the others under exactly this id,
                                and given to Codex as its model. Needs --codex
    --agy <path>                the Antigravity CLI to run for the --agy-model models [default:
                                agy when --agy-model is given; otherwise none]
    --agy-model <family>        a model the Antigravity CLI serves (repeatable), for example
                                gemini-4-neon or claude-sonnet-5-5: offered beside the others
                                under exactly this id, and given to agy as its model
    --image-model <id>          default model for image generations [default: the first
                                --codex-model]; must be one of the --codex-model ids
    --claude-catalog <on|off>   add Claude Code's resolved model IDs at startup (default off).
    --claude-account <name:key-id,...=absolute-directory>
                                extra Claude profile for listed named key IDs (repeatable)
                                Explicit routes win. Keys still match exact IDs.
    --model <name>              also offer this model name (repeatable); the built-in names are
                                default, haiku, sonnet, opus and fable
    --effort <level>            effort for requests that name none: low, medium, high, xhigh or
                                max [default: none, the CLI's own]
    --max-runs <n>              CLI runs at the same time, waiting ones included [default: 8;
                                each is a CLI process of some 200 to 250 MB]. When all are
                                taken, a new request ends the run with the same key that has
                                waited longest for tool results; if the client comes back for that
                                one, its conversation goes on in a fresh run. A named key (--keys)
                                may have its own --max-runs at once, or half of this number (at
                                least 1) when it has none, and at that number the same holds
                                among its own runs. No request ends another key's run.
    --max-body <bytes>          largest request body [default: 25165824 = 24 MiB, room for a
                                few full-size images; 2097152 is plenty for text only]
    --max-messages <n>          most messages in one request [default: 2048]
    --max-tools <n>             most tools in one request [default: 128]
    --max-schema <bytes>        largest description + parameters of one tool [default: 65536]
    --max-system <bytes>        longest system prompt: every system message of the request,
                                joined [default: 1048576 = 1 MiB]
    --max-calls <n>             most tool calls in one model turn [default: 64]
    --max-rounds <n>            most tool rounds in one run [default: 1000]
    --max-images <n>            most images in one request, earlier messages included
                                [default: 20; 0 refuses every image]
    --max-image-bytes <bytes>   largest image, decoded [default: 5242880 = 5 MiB]
    --output-tokens <n>         most output tokens of one model turn when the client sets no real
                                limit; the CLI lowers it to the model's own cap [default: 128000]
    --ignore-max-tokens-from <n>
                                a client max_tokens at or above this is read as 'as much as you
                                need' and not enforced; a lower one limits the answer's visible
                                text (about 4 characters a token; thinking does not count)
                                [default: 32000]
    --client-note <on|off>      with on, a request that offers tools gets one fixed paragraph of
                                the gateway's own at the end of its system prompt: the CLI tells
                                the model the platform and working directory of the gateway's
                                machine, and the paragraph says that these are the server's and
                                that the tools run on the client's machine, whose system is
                                unknown. off adds nothing. A request without tools never gets
                                it [default: on]
    --thinking <request|always> whether the Claude CLI's model thinks before it answers. With
                                request it does when the request asks: an Anthropic `thinking`
                                of type enabled or adaptive, or an effort above low
                                (output_config.effort, reasoning_effort, reasoning.effort), or
                                the gateway's own --effort when the request names none. Any
                                other run gets MAX_THINKING_TOKENS=0, which switches thinking
                                off on the models where the CLI can. always sets nothing: the
                                CLI thinks before every answer. Codex runs are not touched
                                [default: request]
    --followup-timeout <secs>   how long a run waits for the client's tool results, and how long
                                it waits for a streaming client that has stopped reading
                                [default: 1800]
    --session-idle-timeout <secs>
                                keep an idle Claude conversation between user turns [default: 3540]
    --codex-session-idle-timeout <secs>
                                keep a private Codex thread between user turns [default: 1800]
    --agy-session-idle-timeout <secs>
                                keep a saved Antigravity conversation between user turns [default: 1800]
    --run-timeout <secs>        maximum run duration (per user turn for persistent Claude
                                sessions, including tool waits) [default: 10800]
    --auth-failures <n>         wrong keys from one address before it is locked out [default: 5].
                                Only a key that is sent and wrong counts (not a missing one);
                                a loopback peer that is not a --trusted-proxy is never locked out
    --lockout <secs>            how long such an address is locked out; tries while locked do
                                not make it longer [default: 300]
    --heartbeat <secs>          keep-alive interval on streams [default: 15]
    -h, --help                  this text
    -V, --version               the version

ENVIRONMENT
    MODEL_GATEWAY_KEY           the key (instead of --key-file)
    ANTHROPIC_API_KEY           passed on to the CLI if set (the safe choice for a server)
    CLAUDE_CODE_OAUTH_TOKEN     passed on to the CLI if set and ANTHROPIC_API_KEY is not
    Otherwise the CLI uses the login of the user the gateway runs as. The CLI gets no other
    variables than PATH, the home and temp directories and the few it needs to find its login.
    CODEX_HOME                  passed on to the Codex CLI if set: where it keeps its login
                                (`codex login` as the gateway's user) [default: ~/.codex]. It
                                gets no credential from the gateway and none of the Claude CLI's
                                variables.
";

/// What the command line asks for.
#[derive(Debug)]
pub enum Command {
    Serve(Box<Config>),
    /// Print a systemd user unit for this config; the arguments as given (after `systemd-unit`).
    Unit(Box<Config>, Vec<OsString>),
    /// `gateway-conf`: the limits among these serving options as config file lines (see
    /// `unit::gateway_conf`).
    GatewayConf(Vec<OsString>),
    /// Check the options and print the config they make (no secret is printed).
    Check(Box<Config>),
    /// An operator command (`status`, `usage`, `keys`, `public`, `recent`, `blocked`, `block`,
    /// `unblock`, `admin-stdio` or `migrate`), with the arguments after it (see `ctl`).
    Ctl(String, Vec<OsString>),
    Keygen,
    Help,
    Version,
}

/// How the CLI is signed in, when the gateway passes a credential on.
#[derive(Debug, Clone)]
pub enum Credential {
    ApiKey(Secret),
    OauthToken(Secret),
}

/// Limits that protect the host and the service. They are resource bounds, not rules for the
/// model: the client decides what its assistant may do, and each default is looser than the client's
/// own limit of the same kind.
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_runs: usize,
    pub max_body: usize,
    pub max_messages: usize,
    pub max_tools: usize,
    pub max_schema: usize,
    pub max_system: usize,
    pub max_calls: usize,
    pub max_rounds: u32,
    /// Most images in one request, earlier messages included.
    pub max_images: usize,
    /// Largest image, decoded.
    pub max_image_bytes: usize,
    /// Output tokens of one model turn when the client's `max_tokens` is not enforced.
    pub output_tokens: u32,
    /// A client `max_tokens` at or above this is not enforced.
    pub ignore_max_tokens_from: u32,
    /// Whether a request that offers tools gets [`crate::openai::CLIENT_NOTE`] in its system
    /// prompt. Not a bound, but set and changed like one.
    pub client_note: bool,
    /// Whether a Claude run thinks only when its request asks (see [`crate::cli::thinking_tokens`]).
    /// Not a bound either.
    pub thinking: ThinkingMode,
    pub claude_mode: ClaudeMode,
    pub followup_timeout: Duration,
    pub claude_idle_timeout: Duration,
    pub codex_idle_timeout: Duration,
    pub agy_idle_timeout: Duration,
    pub run_timeout: Duration,
    pub auth_failures: u32,
    pub lockout: Duration,
    pub heartbeat: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClaudeMode {
    #[default]
    Json,
    Cli,
}

impl ClaudeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Cli => "cli",
        }
    }
}

/// `--thinking`: when the Claude CLI's model thinks before it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThinkingMode {
    /// Only when the request asks for it.
    #[default]
    Request,
    /// Before every answer, as the CLI does by itself: the gateway sets nothing.
    Always,
}

impl ThinkingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ThinkingMode::Request => "request",
            ThinkingMode::Always => "always",
        }
    }
}

/// The largest value each numeric option takes: far beyond any real use, and small enough that
/// nothing the gateway computes from it can overflow.
const MAX_SECS: u64 = 366 * 24 * 3600;
const MAX_COUNT: usize = 1_000_000;

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_runs: 8,
            // Room for a few full-size images; a text-only setup can lower it.
            max_body: 24 * 1024 * 1024,
            max_messages: 2048,
            max_tools: 128,
            max_schema: 64 * 1024,
            max_system: 1024 * 1024,
            max_calls: 64,
            max_rounds: 1000,
            max_images: 20,
            max_image_bytes: 5 * 1024 * 1024,
            output_tokens: 128_000,
            ignore_max_tokens_from: 32_000,
            client_note: true,
            thinking: ThinkingMode::Request,
            claude_mode: ClaudeMode::Json,
            followup_timeout: Duration::from_secs(1800),
            claude_idle_timeout: Duration::from_secs(3540),
            codex_idle_timeout: Duration::from_secs(1800),
            agy_idle_timeout: Duration::from_secs(1800),
            run_timeout: Duration::from_secs(10800),
            auth_failures: 5,
            lockout: Duration::from_secs(300),
            heartbeat: Duration::from_secs(15),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClaudeAccount {
    pub name: String,
    pub keys: Vec<String>,
    pub dir: PathBuf,
}

impl ClaudeAccount {
    fn parse(s: &str) -> Option<Self> {
        let (acl, path) = s.split_once('=')?;
        let (name, ids) = acl.split_once(':')?;
        let dir = PathBuf::from(path);
        if name == "default"
            || !(1..=48).contains(&name.len())
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            || !dir.is_absolute()
        {
            return None;
        }
        let keys: Vec<_> = ids.split(',').map(str::to_owned).collect();
        if keys.iter().any(|k| k.len() != 8 || !k.bytes().all(|b| b.is_ascii_hexdigit())) {
            return None;
        }
        Some(Self { name: name.to_owned(), keys, dir })
    }
    pub fn allows(&self, id: Option<&str>) -> bool {
        id.is_some_and(|id| self.keys.iter().any(|k| k == id))
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub host: IpAddr,
    pub port: u16,
    pub mcp_port: u16,
    pub allow_public: bool,
    /// The keys the client may send; empty means none is asked for (loopback only).
    pub keys: Vec<Secret>,
    /// Where the unnamed keys were read from (`--key-file`), when they came from a file.
    pub key_file: Option<PathBuf>,
    /// The named keys' file (`--keys`), hashed keys reloaded while the gateway runs.
    pub keys_path: Option<PathBuf>,
    /// Where the usage history and the admin channel live (`--state-dir`).
    pub state_dir: PathBuf,
    /// The key came from `MODEL_GATEWAY_KEY` (a unit file would not carry it).
    pub key_from_env: bool,
    pub claude: PathBuf,
    pub claude_catalog: bool,
    /// Display metadata only. A floating alias is still passed to Claude unchanged.
    pub claude_aliases: std::collections::BTreeMap<String, String>,
    /// Only generated collision routes translate at the CLI boundary.
    pub upstream_models: std::collections::BTreeMap<String, String>,
    pub claude_accounts: Vec<ClaudeAccount>,
    pub model_limits: std::collections::HashMap<String, crate::openai::ModelLimits>,
    /// The Codex CLI (`--codex`); without it no model is served by Codex.
    pub codex: Option<PathBuf>,
    /// The Antigravity CLI (`--agy`, default `agy` when `--agy-model` is given); without
    /// `--agy-model` no model is served by Antigravity.
    pub agy: Option<PathBuf>,
    /// Every model offered: the Claude CLI's, then the Codex CLI's, then the Antigravity CLI's.
    pub models: Vec<String>,
    /// Of `models`: the ones the Codex CLI serves (`--codex-model`).
    pub codex_models: Vec<String>,
    /// Of `models`: the ones the Antigravity CLI serves (`--agy-model`).
    pub agy_models: Vec<String>,
    /// An override for the default Images API model (`--image-model`).
    pub image_model: Option<String>,
    /// Browser origins allowed by CORS (`*` for any); empty: no CORS headers at all.
    pub cors_origins: Vec<String>,
    /// Proxies whose client header the lockout believes.
    pub trusted_proxies: Vec<IpAddr>,
    pub client_ip_header: ClientIpHeader,
    /// The effort for requests that name none.
    pub effort: Option<String>,
    pub limits: Limits,
    pub credential: Option<Credential>,
    /// The file given with `--config`, made absolute: where the panels save the limits so that
    /// they outlast a restart (see `limits`).
    pub config_file: Option<PathBuf>,
    /// The limits named on the command line (not only in the config file). They win over the
    /// file, so saving them to it would change nothing at the next start.
    pub limits_on_command_line: Vec<String>,
}

impl Config {
    /// Whether a request for this model runs the Codex CLI.
    pub fn is_codex(&self, model: &str) -> bool {
        self.codex.is_some() && self.codex_models.iter().any(|m| m == model)
    }

    /// Whether a request for this model runs the Antigravity CLI (`agy`).
    pub fn is_agy(&self, model: &str) -> bool {
        self.agy.is_some() && self.agy_models.iter().any(|m| m == model)
    }

    pub fn default_image_model(&self) -> Option<&str> {
        self.image_model.as_deref().or_else(|| self.codex_models.first().map(String::as_str))
    }
}

/// Where an address sits, for the bind rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressKind {
    Loopback,
    Private,
    Public,
}

pub fn address_kind(ip: IpAddr) -> AddressKind {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) if v4.is_loopback() => AddressKind::Loopback,
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            if a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168) {
                AddressKind::Private
            } else {
                AddressKind::Public
            }
        }
        IpAddr::V6(v6) if v6.is_loopback() => AddressKind::Loopback,
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            if first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80 {
                AddressKind::Private
            } else {
                AddressKind::Public
            }
        }
    }
}

/// Whether the gateway may listen on `ip`.
pub fn check_bind(ip: IpAddr, allow_public: bool, has_key: bool) -> Result<(), String> {
    match address_kind(ip) {
        AddressKind::Loopback => Ok(()),
        _ if !has_key => Err(format!(
            "refusing to listen on {ip} without a key: set one with --key-file or MODEL_GATEWAY_KEY \
             (model-gateway keygen makes one)"
        )),
        AddressKind::Private => Ok(()),
        AddressKind::Public if allow_public => Ok(()),
        AddressKind::Public => Err(format!(
            "{ip} is not a loopback or private address; pass --allow-public if it really should be reachable"
        )),
    }
}

/// The gateway's state directory when none is given: `$XDG_STATE_HOME/model-gateway` or
/// `~/.local/state/model-gateway` on Unix, `%LOCALAPPDATA%\model-gateway` on Windows.
pub fn default_state_dir(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| env(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(windows) {
        return set("LOCALAPPDATA").map(|d| d.join("model-gateway"));
    }
    set("XDG_STATE_HOME")
        .or_else(|| set("HOME").map(|h| h.join(".local").join("state")))
        .map(|d| d.join("model-gateway"))
}

/// Where `model-gateway keys` keeps the keys file when `--keys` is not given:
/// `$XDG_CONFIG_HOME/model-gateway/keys.json` or `~/.config/model-gateway/keys.json` on Unix,
/// `%APPDATA%\model-gateway\keys.json` on Windows.
pub fn default_keys_path(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| env(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let dir = if cfg!(windows) {
        set("APPDATA")
    } else {
        set("XDG_CONFIG_HOME").or_else(|| set("HOME").map(|h| h.join(".config")))
    };
    dir.map(|d| d.join("model-gateway").join("keys.json"))
}

/// A model name given with `--model`: it ends up on the CLI's command line, so it must look like
/// a model name and never like a flag.
pub fn valid_model_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-[]".contains(&b))
}

/// A CORS origin as browsers send it: `*`, or `http(s)://host[:port]` (lower-cased).
pub fn valid_origin(origin: &str) -> Option<String> {
    if origin == "*" {
        return Some(origin.to_string());
    }
    let lower = origin.to_ascii_lowercase();
    let rest = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://"))?;
    let ok = !rest.is_empty()
        && rest.len() <= 253
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.:[]".contains(&b))
        && !rest.starts_with([':', '.', '-']);
    ok.then_some(lower)
}

fn valid_key(key: &str) -> bool {
    (32..=512).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic())
}

fn is_key_flag(flag: &str) -> bool {
    matches!(flag, "--key" | "--api-key" | "--token") || flag.starts_with("--key=")
}

/// Parses the command line. `env` reads the environment (injected for tests). Errors never
/// contain a flag's value, so a key put on the command line by mistake is not echoed.
pub fn parse(mut args: Vec<OsString>, env: &dyn Fn(&str) -> Option<String>) -> Result<Command, String> {
    let mut check = false;
    let unit = match args.first().and_then(|a| a.to_str()) {
        Some("keygen") => {
            return if args.len() > 1 { Err("keygen takes no arguments".into()) } else { Ok(Command::Keygen) };
        }
        Some(
            sub @ ("status" | "usage" | "keys" | "limits" | "public" | "recent" | "blocked" | "block" | "unblock"
            | "allowed" | "allow" | "disallow" | "access" | "web" | "admin-stdio" | "migrate"),
        ) => {
            let sub = sub.to_string();
            args.remove(0);
            return Ok(Command::Ctl(sub, args));
        }
        Some("check") => {
            args.remove(0);
            check = true;
            false
        }
        Some("systemd-unit") => {
            args.remove(0);
            true
        }
        Some("gateway-conf") => {
            args.remove(0);
            // Checked as serving options (without the file to write), then made into the file.
            let (_, rest) = crate::unit::take_file(args.clone(), "--write")?;
            let (_, rest) = take_config(rest)?;
            parse_serve(rest, env)?;
            return Ok(Command::GatewayConf(args));
        }
        _ => false,
    };
    let given = args.clone();
    // `--limits-in` is the unit's, not the gateway's (see `unit`).
    let args = if unit { crate::unit::take_file(args, "--limits-in")?.1 } else { args };
    let (config_file, rest) = take_config(args)?;
    let mut all = match &config_file {
        Some(path) => read_config(path)?,
        None => Vec::new(),
    };
    let on_command_line = limits_named(&rest);
    all.extend(rest);
    let with_file = |mut config: Box<Config>| {
        config.config_file = config_file.as_ref().map(|f| std::path::absolute(f).unwrap_or_else(|_| f.clone()));
        config.limits_on_command_line = on_command_line.clone();
        config
    };
    match parse_serve(all, env)? {
        Command::Serve(config) if unit => Ok(Command::Unit(with_file(config), given)),
        Command::Serve(config) if check => Ok(Command::Check(with_file(config))),
        Command::Serve(config) => Ok(Command::Serve(with_file(config))),
        other => Ok(other),
    }
}

/// The limits these arguments name (`max-runs` for `--max-runs 4`), in their order, once each.
pub fn limits_named(args: &[OsString]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for arg in args {
        if let Some(flag) = arg.to_str().filter(|f| LIMIT_FLAGS.contains(f)) {
            let name = flag.trim_start_matches('-').to_string();
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// Takes `--config <path>` out of the arguments.
fn take_config(args: Vec<OsString>) -> Result<(Option<PathBuf>, Vec<OsString>), String> {
    let mut config = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if arg == "--config" {
            let path = it.next().ok_or("--config needs a value")?;
            if config.replace(PathBuf::from(path)).is_some() {
                return Err("--config may be given once".into());
            }
        } else {
            rest.push(arg);
        }
    }
    Ok((config, rest))
}

/// The config file as arguments, in its order. Errors name the line, never its text.
fn read_config(path: &Path) -> Result<Vec<OsString>, String> {
    let meta = std::fs::metadata(path).map_err(|_| "the config file cannot be read".to_string())?;
    if !meta.is_file() || meta.len() > MAX_CONFIG {
        return Err("the config file is not a file of at most 64 KiB".into());
    }
    let text =
        std::fs::read_to_string(path).map_err(|_| "the config file cannot be read (is it UTF-8?)".to_string())?;
    read_config_text(&text)
}

/// A config file's text as arguments, in its order. Errors name the line, never its text.
pub fn read_config_text(text: &str) -> Result<Vec<OsString>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let n = n + 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            return Err(format!("line {n} of the config file is not `name = value`"));
        };
        let (name, value) = (name.trim(), value.trim());
        let flag = format!("--{name}");
        if is_key_flag(&flag) {
            return Err(format!("line {n} of the config file: a key is never taken from it; use key-file"));
        }
        match name {
            "config" | "help" | "version" | "h" | "V" => {
                return Err(format!("line {n} of the config file names an option that cannot be set there"));
            }
            "allow-public" => match value {
                "true" | "yes" | "1" => out.push(OsString::from(flag)),
                "false" | "no" | "0" => {}
                _ => return Err(format!("line {n} of the config file: allow-public is true or false")),
            },
            _ if name.is_empty() || value.is_empty() => {
                return Err(format!("line {n} of the config file has no name or no value"));
            }
            _ => {
                out.push(OsString::from(flag));
                out.push(OsString::from(value));
            }
        }
    }
    Ok(out)
}

fn parse_serve(args: Vec<OsString>, env: &dyn Fn(&str) -> Option<String>) -> Result<Command, String> {
    let mut args = args.into_iter();
    let mut host: IpAddr = IpAddr::from([127, 0, 0, 1]);
    let mut port = 18090u16;
    let mut mcp_port = 0u16;
    let mut allow_public = false;
    let mut key_file: Option<PathBuf> = None;
    let mut keys_path: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut claude = PathBuf::from("claude");
    let mut claude_catalog = false;
    let mut claude_accounts = Vec::<ClaudeAccount>::new();
    let mut codex: Option<PathBuf> = None;
    let mut agy: Option<PathBuf> = None;
    let mut models: Vec<String> = BUILTIN_MODELS.iter().map(|m| m.to_string()).collect();
    let mut codex_models: Vec<String> = Vec::new();
    let mut agy_models: Vec<String> = Vec::new();
    let mut image_model: Option<String> = None;
    let mut cors_origins: Vec<String> = Vec::new();
    let mut trusted_proxies: Vec<IpAddr> = Vec::new();
    let mut client_ip_header = ClientIpHeader::default();
    let mut effort: Option<String> = None;
    let mut limits = Limits::default();

    while let Some(arg) = args.next() {
        let Some(flag) = arg.to_str().map(str::to_owned) else {
            return Err("an argument is not valid text".into());
        };
        let mut value =
            |name: &str| -> Result<OsString, String> { args.next().ok_or_else(|| format!("{name} needs a value")) };
        let text = |v: OsString, name: &str| -> Result<String, String> {
            v.into_string().map_err(|_| format!("the value of {name} is not valid text"))
        };
        match flag.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--host" => {
                host =
                    text(value("--host")?, "--host")?.parse().map_err(|_| "--host must be an IP address".to_string())?
            }
            "--port" => port = number(value("--port")?, "--port")?,
            "--mcp-port" => mcp_port = number(value("--mcp-port")?, "--mcp-port")?,
            "--allow-public" => allow_public = true,
            "--keys" => keys_path = Some(PathBuf::from(value("--keys")?)),
            "--state-dir" => state_dir = Some(PathBuf::from(value("--state-dir")?)),
            "--cors-origin" => {
                let origin = text(value("--cors-origin")?, "--cors-origin")?;
                let origin = valid_origin(&origin).ok_or(
                    "a --cors-origin is * or scheme://host[:port] (http or https, no path), for example \
                     https://chat.example.org",
                )?;
                if !cors_origins.contains(&origin) {
                    cors_origins.push(origin);
                }
            }
            "--trusted-proxy" => {
                let ip: IpAddr = text(value("--trusted-proxy")?, "--trusted-proxy")?
                    .parse()
                    .map_err(|_| "--trusted-proxy must be an IP address".to_string())?;
                if !trusted_proxies.contains(&ip) {
                    trusted_proxies.push(ip);
                }
            }
            "--client-ip-header" => {
                client_ip_header =
                    match text(value("--client-ip-header")?, "--client-ip-header")?.to_ascii_lowercase().as_str() {
                        "x-forwarded-for" => ClientIpHeader::ForwardedFor,
                        "cf-connecting-ip" => ClientIpHeader::CfConnectingIp,
                        _ => return Err("--client-ip-header is x-forwarded-for or cf-connecting-ip".into()),
                    }
            }
            "--key-file" => key_file = Some(PathBuf::from(value("--key-file")?)),
            "--claude" => claude = PathBuf::from(value("--claude")?),
            "--claude-account" => {
                let account = value("--claude-account")?
                    .to_str()
                    .and_then(ClaudeAccount::parse)
                    .ok_or("--claude-account needs name:key-id,...=absolute-directory")?;
                if claude_accounts.iter().any(|a| a.name == account.name || a.dir == account.dir) {
                    return Err("duplicate Claude account or directory".into());
                }
                claude_accounts.push(account);
            }
            "--claude-catalog" => {
                claude_catalog = match value("--claude-catalog")?.to_str() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => return Err("--claude-catalog is on or off".into()),
                };
            }
            "--model" => {
                let name = text(value("--model")?, "--model")?;
                if !valid_model_name(&name) {
                    return Err("a --model name may hold letters, digits and . _ : - [ ] (at most 64)".into());
                }
                if !models.contains(&name) {
                    models.push(name);
                }
            }
            "--codex" => codex = Some(PathBuf::from(value("--codex")?)),
            "--codex-model" => {
                // It ends up on Codex's command line as `-m <id>`: the same strict form.
                let name = text(value("--codex-model")?, "--codex-model")?;
                if !valid_model_name(&name) {
                    return Err("a --codex-model id may hold letters, digits and . _ : - [ ] (at most 64)".into());
                }
                if !codex_models.contains(&name) {
                    codex_models.push(name);
                }
            }
            "--agy" => agy = Some(PathBuf::from(value("--agy")?)),
            "--agy-model" => {
                // It ends up on agy's command line as `--model <family>`: the same strict form.
                let name = text(value("--agy-model")?, "--agy-model")?;
                if !valid_model_name(&name) {
                    return Err("an --agy-model name may hold letters, digits and . _ : - [ ] (at most 64)".into());
                }
                if !agy_models.contains(&name) {
                    agy_models.push(name);
                }
            }
            "--image-model" => image_model = Some(text(value("--image-model")?, "--image-model")?),
            "--effort" => {
                let level = text(value("--effort")?, "--effort")?;
                if !EFFORTS.contains(&level.as_str()) {
                    return Err("--effort is one of low, medium, high, xhigh, max".into());
                }
                effort = Some(level);
            }
            other if LIMIT_FLAGS.contains(&other) => apply_limit(&mut limits, other, value(other)?)?,
            other if is_key_flag(other) => {
                return Err("a key is never taken on the command line (it would show in the process list); \
                     use --key-file or MODEL_GATEWAY_KEY"
                    .into())
            }
            _ => return Err("unknown argument (see --help)".into()),
        }
    }

    // A model is served by one CLI: which one is decided by its name alone.
    match (&codex, codex_models.is_empty()) {
        (None, false) => return Err("--codex-model needs --codex, the Codex CLI to run".into()),
        (Some(_), true) => return Err("--codex needs at least one --codex-model, a model for it to serve".into()),
        _ => {}
    }
    match (&agy, agy_models.is_empty()) {
        (None, false) => agy = Some(PathBuf::from("agy")),
        (Some(_), true) => return Err("--agy needs at least one --agy-model, a model for it to serve".into()),
        _ => {}
    }
    if codex_models.iter().any(|m| models.contains(m)) {
        return Err("a --codex-model has the name of a model the Claude CLI serves".into());
    }
    if agy_models.iter().any(|m| models.contains(m)) {
        return Err("an --agy-model has the name of a model the Claude CLI serves".into());
    }
    if agy_models.iter().any(|m| codex_models.contains(m)) {
        return Err("an --agy-model has the name of a model the Codex CLI serves".into());
    }
    if image_model.as_ref().is_some_and(|m| !codex_models.contains(m)) {
        return Err("--image-model must name a model served by --codex-model".into());
    }
    models.extend(codex_models.iter().cloned());
    models.extend(agy_models.iter().cloned());

    let mut key_from_env = false;
    let keys = match &key_file {
        Some(path) => read_key_file(path)?,
        None => match env("MODEL_GATEWAY_KEY") {
            Some(k) if !k.trim().is_empty() => {
                let k = k.trim().to_string();
                if !valid_key(&k) {
                    return Err("MODEL_GATEWAY_KEY must be 32 to 512 printable characters without spaces".into());
                }
                key_from_env = true;
                vec![Secret::new(k)]
            }
            _ => Vec::new(),
        },
    };
    // Named keys, and the store is read now so that a broken file stops the start.
    let key_store = crate::keys::KeyStore::new(keys.clone(), keys_path.clone())?;
    check_bind(host, allow_public, key_store.required())?;
    let state_dir = match state_dir {
        Some(dir) => dir,
        None => default_state_dir(env).ok_or("cannot find a directory for the gateway's state; give --state-dir")?,
    };

    let credential = match (env("ANTHROPIC_API_KEY"), env("CLAUDE_CODE_OAUTH_TOKEN")) {
        (Some(k), _) if !k.is_empty() => Some(Credential::ApiKey(Secret::new(k))),
        (_, Some(t)) if !t.is_empty() => Some(Credential::OauthToken(Secret::new(t))),
        _ => None,
    };

    Ok(Command::Serve(Box::new(Config {
        host,
        port,
        mcp_port,
        allow_public,
        cors_origins,
        trusted_proxies,
        client_ip_header,
        keys,
        key_file,
        keys_path,
        state_dir,
        key_from_env,
        claude,
        claude_catalog,
        claude_aliases: Default::default(),
        upstream_models: Default::default(),
        claude_accounts,
        model_limits: Default::default(),
        codex,
        agy,
        models,
        codex_models,
        agy_models,
        image_model,
        effort,
        limits,
        credential,
        config_file: None,
        limits_on_command_line: Vec::new(),
    })))
}

/// The flags that set a limit.
pub const LIMIT_FLAGS: [&str; 23] = [
    "--max-runs",
    "--max-body",
    "--max-messages",
    "--max-tools",
    "--max-schema",
    "--max-system",
    "--max-calls",
    "--max-rounds",
    "--max-images",
    "--max-image-bytes",
    "--output-tokens",
    "--ignore-max-tokens-from",
    "--client-note",
    "--thinking",
    "--claude-mode",
    "--followup-timeout",
    "--session-idle-timeout",
    "--codex-session-idle-timeout",
    "--agy-session-idle-timeout",
    "--run-timeout",
    "--auth-failures",
    "--lockout",
    "--heartbeat",
];

/// Sets one limit from its flag and value, checked as on the command line.
pub fn apply_limit(limits: &mut Limits, flag: &str, v: OsString) -> Result<(), String> {
    match flag {
        "--max-runs" => limits.max_runs = bounded(v, "--max-runs", 1024)?,
        "--max-body" => limits.max_body = bounded(v, "--max-body", 1 << 30)?,
        "--max-messages" => limits.max_messages = bounded(v, "--max-messages", MAX_COUNT)?,
        "--max-tools" => limits.max_tools = bounded(v, "--max-tools", 10_000)?,
        "--max-schema" => limits.max_schema = bounded(v, "--max-schema", 64 << 20)?,
        "--max-system" => limits.max_system = bounded(v, "--max-system", 64 << 20)?,
        "--max-calls" => limits.max_calls = bounded(v, "--max-calls", 10_000)?,
        "--max-rounds" => limits.max_rounds = bounded(v, "--max-rounds", 1_000_000)?,
        "--max-images" => {
            limits.max_images = number(v, "--max-images")?;
            if limits.max_images > 10_000 {
                return Err("--max-images must be at most 10000".into());
            }
        }
        "--max-image-bytes" => limits.max_image_bytes = bounded(v, "--max-image-bytes", 256 << 20)?,
        "--output-tokens" => limits.output_tokens = bounded(v, "--output-tokens", 100_000_000)?,
        "--ignore-max-tokens-from" => {
            limits.ignore_max_tokens_from = bounded(v, "--ignore-max-tokens-from", 100_000_000)?
        }
        "--client-note" => {
            limits.client_note = match v.to_str() {
                Some("on" | "true" | "yes" | "1") => true,
                Some("off" | "false" | "no" | "0") => false,
                _ => return Err("--client-note is on or off".into()),
            }
        }
        "--claude-mode" => {
            limits.claude_mode = match v.to_str() {
                Some("json") => ClaudeMode::Json,
                Some("cli") => ClaudeMode::Cli,
                _ => return Err("--claude-mode is json or cli".into()),
            };
        }
        "--thinking" => {
            limits.thinking = match v.to_str() {
                Some("request") => ThinkingMode::Request,
                Some("always") => ThinkingMode::Always,
                _ => return Err("--thinking is request or always".into()),
            }
        }
        "--followup-timeout" => limits.followup_timeout = secs(v, "--followup-timeout")?,
        "--session-idle-timeout" => limits.claude_idle_timeout = secs(v, "--session-idle-timeout")?,
        "--codex-session-idle-timeout" => limits.codex_idle_timeout = secs(v, "--codex-session-idle-timeout")?,
        "--agy-session-idle-timeout" => limits.agy_idle_timeout = secs(v, "--agy-session-idle-timeout")?,
        "--run-timeout" => limits.run_timeout = secs(v, "--run-timeout")?,
        "--auth-failures" => limits.auth_failures = bounded(v, "--auth-failures", 1_000_000)?,
        "--lockout" => limits.lockout = secs(v, "--lockout")?,
        "--heartbeat" => limits.heartbeat = secs(v, "--heartbeat")?,
        _ => return Err("unknown limit".into()),
    }
    Ok(())
}

fn read_key_file(path: &Path) -> Result<Vec<Secret>, String> {
    let meta = std::fs::metadata(path).map_err(|_| "the key file cannot be read".to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err("the key file is readable by group or others; chmod 600 it".into());
        }
    }
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return Err("the key file is not a file of at most 64 KiB".into());
    }
    let text = std::fs::read_to_string(path).map_err(|_| "the key file cannot be read".to_string())?;
    let mut keys = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if !valid_key(line) {
            return Err("each key in the key file must be 32 to 512 printable characters without spaces".into());
        }
        keys.push(Secret::new(line.to_string()));
    }
    if keys.is_empty() || keys.len() > MAX_KEYS {
        return Err("the key file must hold 1 to 16 keys, one per line".into());
    }
    Ok(keys)
}

fn number<T: std::str::FromStr>(v: OsString, name: &str) -> Result<T, String> {
    v.to_str().and_then(|s| s.parse().ok()).ok_or_else(|| format!("{name} must be a number"))
}

fn positive<T: std::str::FromStr + PartialOrd + Default>(v: OsString, name: &str) -> Result<T, String> {
    let n: T = number(v, name)?;
    if n <= T::default() {
        return Err(format!("{name} must be more than 0"));
    }
    Ok(n)
}

/// A positive number of at most `max`.
fn bounded<T>(v: OsString, name: &str, max: T) -> Result<T, String>
where
    T: std::str::FromStr + PartialOrd + Default + std::fmt::Display + Copy,
{
    let n: T = positive(v, name)?;
    if n > max {
        return Err(format!("{name} must be at most {max}"));
    }
    Ok(n)
}

fn secs(v: OsString, name: &str) -> Result<Duration, String> {
    Ok(Duration::from_secs(bounded(v, name, MAX_SECS)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    const KEY: &str = "0123456789abcdef0123456789abcdef";

    fn serve(list: &[&str], env: &dyn Fn(&str) -> Option<String>) -> Box<Config> {
        let mut list = list.to_vec();
        if !list.contains(&"--state-dir") {
            list.extend(["--state-dir", "unused"]);
        }
        match parse(args(&list), env) {
            Ok(Command::Serve(cfg)) => cfg,
            other => panic!("expected serve, got {other:?}"),
        }
    }

    #[test]
    fn interactive_claude_accepts_cli_login_or_explicit_credentials() {
        assert_eq!(serve(&[], &no_env).limits.claude_mode, ClaudeMode::Json);
        for key in ["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"] {
            let cfg = serve(&["--claude-mode", "cli"], &|k| (k == key).then(|| "fake".into()));
            assert_eq!(cfg.limits.claude_mode, ClaudeMode::Cli);
        }
        let cfg = serve(&["--claude-mode", "cli"], &no_env);
        assert_eq!(cfg.limits.claude_mode, ClaudeMode::Cli);
        assert!(cfg.credential.is_none());
        assert!(apply_limit(&mut Limits::default(), "--claude-mode", "wrong".into()).is_err());
    }

    #[test]
    fn classifies_addresses() {
        let kind = |s: &str| address_kind(s.parse().unwrap());
        assert_eq!(kind("127.0.0.1"), AddressKind::Loopback);
        assert_eq!(kind("127.8.9.10"), AddressKind::Loopback);
        assert_eq!(kind("::1"), AddressKind::Loopback);
        assert_eq!(kind("::ffff:127.0.0.1"), AddressKind::Loopback);
        assert_eq!(kind("10.8.0.1"), AddressKind::Private);
        assert_eq!(kind("172.16.0.1"), AddressKind::Private);
        assert_eq!(kind("172.31.255.1"), AddressKind::Private);
        assert_eq!(kind("172.32.0.1"), AddressKind::Public);
        assert_eq!(kind("192.168.1.10"), AddressKind::Private);
        assert_eq!(kind("fd00::1"), AddressKind::Private);
        assert_eq!(kind("fe80::1"), AddressKind::Private);
        assert_eq!(kind("0.0.0.0"), AddressKind::Public);
        assert_eq!(kind("::"), AddressKind::Public);
        assert_eq!(kind("8.8.8.8"), AddressKind::Public);
        assert_eq!(kind("2001:db8::1"), AddressKind::Public);
        assert_eq!(kind("100.64.0.1"), AddressKind::Public);
    }

    #[test]
    fn bind_rules() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(check_bind(ip("127.0.0.1"), false, false).is_ok());
        assert!(check_bind(ip("10.8.0.1"), false, false).is_err());
        assert!(check_bind(ip("10.8.0.1"), false, true).is_ok());
        assert!(check_bind(ip("0.0.0.0"), false, true).is_err());
        assert!(check_bind(ip("0.0.0.0"), true, false).is_err());
        assert!(check_bind(ip("0.0.0.0"), true, true).is_ok());
    }

    #[test]
    fn parses_token_limits_and_cors_origins() {
        let cfg = serve(&[], &no_env);
        assert_eq!((cfg.limits.output_tokens, cfg.limits.ignore_max_tokens_from), (128_000, 32_000));
        assert!(cfg.limits.client_note, "the note about the client's machine is on unless switched off");
        let mut limits = Limits::default();
        for (word, on) in [("off", false), ("on", true), ("false", false), ("true", true), ("0", false), ("1", true)] {
            apply_limit(&mut limits, "--client-note", word.into()).unwrap();
            assert_eq!(limits.client_note, on, "{word}");
        }
        assert_eq!(
            apply_limit(&mut limits, "--client-note", "maybe".into()).unwrap_err(),
            "--client-note is on or off"
        );
        assert_eq!(cfg.limits.thinking, ThinkingMode::Request, "thinking follows the request unless told otherwise");
        assert_eq!(serve(&["--thinking", "always"], &no_env).limits.thinking, ThinkingMode::Always);
        apply_limit(&mut limits, "--thinking", "always".into()).unwrap();
        apply_limit(&mut limits, "--thinking", "request".into()).unwrap();
        assert_eq!(limits.thinking.as_str(), "request");
        assert_eq!(
            apply_limit(&mut limits, "--thinking", "never".into()).unwrap_err(),
            "--thinking is request or always"
        );
        assert!(cfg.cors_origins.is_empty());
        let cfg = serve(
            &[
                "--output-tokens",
                "64000",
                "--ignore-max-tokens-from",
                "8000",
                "--cors-origin",
                "https://Chat.Example.org",
                "--cors-origin",
                "http://localhost:3000",
                "--cors-origin",
                "https://chat.example.org",
            ],
            &no_env,
        );
        assert_eq!((cfg.limits.output_tokens, cfg.limits.ignore_max_tokens_from), (64_000, 8_000));
        assert_eq!(cfg.cors_origins, ["https://chat.example.org", "http://localhost:3000"]);
        assert_eq!(serve(&["--cors-origin", "*"], &no_env).cors_origins, ["*"]);
        for bad in [
            &["--output-tokens", "0"][..],
            &["--output-tokens", "lots"],
            &["--ignore-max-tokens-from", "-1"],
            &["--cors-origin", "chat.example.org"],
            &["--cors-origin", "https://chat.example.org/path"],
            &["--cors-origin", "ftp://x"],
            &["--cors-origin", "https://"],
        ] {
            assert!(parse(args(bad), &no_env).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_flags_and_env_key() {
        let env = |name: &str| (name == "MODEL_GATEWAY_KEY").then(|| KEY.to_string());
        let cfg = serve(&["--host", "10.8.0.1", "--model", "claude-haiku-5-5", "--effort", "high"], &env);
        assert_eq!(cfg.keys.len(), 1);
        assert!(cfg.key_from_env);
        assert!(cfg.models.iter().any(|model| model == "claude-haiku-5-5"));
        assert_eq!(cfg.effort.as_deref(), Some("high"));
        assert!(!format!("{cfg:?}").contains(KEY));
        assert!(parse(args(&["--effort", "--dangerously-skip-permissions"]), &no_env).is_err());
        assert!(parse(args(&["--effort", "turbo"]), &no_env).is_err());
    }

    #[test]
    fn refuses_keys_on_the_command_line_without_echoing_them() {
        let err = parse(args(&["--key", KEY]), &no_env).unwrap_err();
        assert!(!err.contains(KEY));
        let err = parse(args(&[&format!("--key={KEY}")]), &no_env).unwrap_err();
        assert!(!err.contains(KEY));
        let err = parse(args(&[KEY]), &no_env).unwrap_err();
        assert!(!err.contains(KEY));
    }

    #[test]
    fn refuses_private_without_key_and_bad_model_names() {
        assert!(parse(args(&["--host", "192.168.1.10"]), &no_env).is_err());
        assert!(parse(args(&["--model", "--dangerously-skip-permissions"]), &no_env).is_err());
        assert!(parse(args(&["--model", "a b"]), &no_env).is_err());
        assert!(matches!(parse(args(&["keygen"]), &no_env), Ok(Command::Keygen)));
        assert!(matches!(
            parse(args(&["systemd-unit", "--port", "1", "--state-dir", "s"]), &no_env),
            Ok(Command::Unit(..))
        ));
    }

    #[test]
    fn codex_models_are_offered_beside_the_others_and_need_the_cli() {
        let cfg = serve(
            &["--codex", "/opt/codex", "--codex-model", "gpt-6.2-sol", "--model", "m1", "--codex-model", "gpt-6.2-sol"],
            &no_env,
        );
        assert_eq!(cfg.codex.as_deref(), Some(Path::new("/opt/codex")));
        assert_eq!(cfg.codex_models, ["gpt-6.2-sol"]);
        assert_eq!(cfg.models, ["default", "haiku", "sonnet", "opus", "fable", "m1", "gpt-6.2-sol"]);
        assert!(cfg.is_codex("gpt-6.2-sol") && !cfg.is_codex("haiku") && !cfg.is_codex("m1"));
        let plain = serve(&[], &no_env);
        assert!(plain.codex.is_none() && !plain.is_codex("gpt-6.2-sol") && !plain.is_codex("default"));
        assert!(!plain.models.iter().any(|model| model == "gpt-6.2-sol"));
        for (bad, says) in [
            (&["--codex-model", "gpt-6.2-sol"][..], "needs --codex"),
            (&["--codex", "codex"], "at least one --codex-model"),
            (&["--codex", "codex", "--codex-model", "--oss"], "letters, digits"),
            (&["--codex", "codex", "--codex-model", "a b"], "letters, digits"),
            (&["--codex", "codex", "--codex-model", "haiku"], "the Claude CLI serves"),
            (&["--codex", "codex", "--codex-model", "m1", "--model", "m1"], "the Claude CLI serves"),
        ] {
            let err = parse(args(bad), &no_env).unwrap_err();
            assert!(err.contains(says), "{bad:?}: {err}");
        }
    }

    #[test]
    fn agy_models_are_offered_beside_the_others_and_validated() {
        // Default `--agy` is `agy` when `--agy-model` is given.
        let cfg = serve(&["--agy-model", "gemini-4-neon", "--agy-model", "gemini-4-neon"], &no_env);
        assert_eq!(cfg.agy.as_deref(), Some(Path::new("agy")));
        assert_eq!(cfg.agy_models, ["gemini-4-neon"]);
        assert_eq!(cfg.models, ["default", "haiku", "sonnet", "opus", "fable", "gemini-4-neon"]);
        assert!(cfg.is_agy("gemini-4-neon") && !cfg.is_agy("haiku") && !cfg.is_codex("gemini-4-neon"));

        // Explicit `--agy` path alongside `--codex` and `--model`.
        let cfg = serve(
            &[
                "--agy",
                "/opt/agy",
                "--agy-model",
                "gemini-4-neon",
                "--agy-model",
                "claude-sonnet-5-5",
                "--codex",
                "/opt/codex",
                "--codex-model",
                "gpt-6.2-sol",
                "--model",
                "m1",
            ],
            &no_env,
        );
        assert_eq!(cfg.agy.as_deref(), Some(Path::new("/opt/agy")));
        assert_eq!(cfg.agy_models, ["gemini-4-neon", "claude-sonnet-5-5"]);
        assert!(cfg.is_agy("gemini-4-neon") && cfg.is_agy("claude-sonnet-5-5") && !cfg.is_agy("gpt-6.2-sol"));

        let plain = serve(&[], &no_env);
        assert!(plain.agy.is_none() && plain.agy_models.is_empty() && !plain.is_agy("gemini-4-neon"));

        for (bad, says) in [
            (&["--agy", "agy"][..], "at least one --agy-model"),
            (&["--agy-model", "--dangerously-skip-permissions"], "letters, digits"),
            (&["--agy-model", "a b"], "letters, digits"),
            (&["--agy-model", "haiku"], "the Claude CLI serves"),
            (&["--agy-model", "m1", "--model", "m1"], "the Claude CLI serves"),
            (&["--codex", "codex", "--codex-model", "shared", "--agy-model", "shared"], "the Codex CLI serves"),
        ] {
            let err = parse(args(bad), &no_env).unwrap_err();
            assert!(err.contains(says), "{bad:?}: {err}");
        }
    }

    #[test]
    fn prefers_the_api_key() {
        let env = |name: &str| match name {
            "ANTHROPIC_API_KEY" => Some("api".to_string()),
            "CLAUDE_CODE_OAUTH_TOKEN" => Some("oauth".to_string()),
            _ => None,
        };
        let cfg = serve(&[], &env);
        assert!(matches!(cfg.credential, Some(Credential::ApiKey(_))));
    }

    fn temp_file(tag: &str, contents: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("model-gateway-cfgtest-{}-{tag}", std::process::id()));
        std::fs::write(&path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    #[test]
    fn reads_a_key_file_with_one_or_several_keys() {
        let good = temp_file("one", &format!("{KEY}\n"));
        let keys = read_key_file(&good).unwrap();
        assert_eq!(keys.len(), 1);
        assert!(keys[0].matches(KEY.as_bytes()));
        let two = temp_file("two", &format!("# phone\n{KEY}\n\n# laptop\n{KEY}xyz\n"));
        assert_eq!(read_key_file(&two).unwrap().len(), 2);
        let short = temp_file("short", "short");
        assert!(read_key_file(&short).is_err());
        let empty = temp_file("empty", "# nothing\n");
        assert!(read_key_file(&empty).is_err());
        for p in [good, two, short, empty] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn the_config_file_and_the_limits_on_the_command_line_are_remembered() {
        let dir = std::env::temp_dir().join(format!("mg-config-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.conf");
        std::fs::write(&path, "max-runs = 3\nheartbeat = 20\n").unwrap();
        let cfg = serve(
            &["--config", path.to_str().unwrap(), "--run-timeout", "60", "--port", "1", "--max-runs", "4"],
            &no_env,
        );
        assert_eq!(cfg.config_file.as_deref(), Some(std::path::absolute(&path).unwrap().as_path()));
        assert_eq!(cfg.limits_on_command_line, ["run-timeout", "max-runs"]);
        assert_eq!((cfg.limits.max_runs, cfg.limits.heartbeat.as_secs()), (4, 20));
        let plain = serve(&["--port", "1"], &no_env);
        assert!(plain.config_file.is_none() && plain.limits_on_command_line.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_a_config_file_and_the_command_line_wins() {
        let file = temp_file(
            "cfg",
            "# the gateway\nport = 18091\nmodel = claude-haiku-5-5\neffort = low\nallow-public = false\n\
             max-runs = 3\nthinking = always\n",
        );
        let path = file.to_str().unwrap();
        let cfg = serve(&["--config", path, "--port", "18092"], &no_env);
        assert_eq!(cfg.port, 18092);
        assert_eq!(cfg.limits.max_runs, 3);
        assert_eq!(cfg.limits.thinking, ThinkingMode::Always);
        assert_eq!(cfg.effort.as_deref(), Some("low"));
        assert!(cfg.models.iter().any(|model| model == "claude-haiku-5-5"));
        let _ = std::fs::remove_file(file);

        let with_key = temp_file("cfgkey", &format!("key = {KEY}\n"));
        let err = parse(args(&["--config", with_key.to_str().unwrap()]), &no_env).unwrap_err();
        assert!(!err.contains(KEY) && err.contains("line 1"), "{err}");
        let _ = std::fs::remove_file(with_key);
        let bad = temp_file("cfgbad", "port 18090\n");
        assert!(parse(args(&["--config", bad.to_str().unwrap()]), &no_env).unwrap_err().contains("line 1"));
        let _ = std::fs::remove_file(bad);
        assert!(parse(args(&["--config", "/no/such/file"]), &no_env).is_err());
    }

    #[test]
    fn the_default_image_model_comes_from_config_or_the_command_line() {
        let file = temp_file(
            "image-model",
            "codex = codex\ncodex-model = gpt-first\ncodex-model = gpt-second\nimage-model = gpt-second\n",
        );
        let path = file.to_str().unwrap();
        assert_eq!(serve(&["--config", path], &no_env).default_image_model(), Some("gpt-second"));
        let cfg = serve(&["--config", path, "--image-model", "gpt-first"], &no_env);
        assert_eq!(cfg.default_image_model(), Some("gpt-first"));
        for options in [&["--image-model", "gpt-first"][..], &["--config", path, "--image-model", "haiku"]] {
            let error = parse(args(options), &no_env).unwrap_err();
            assert!(error.contains("--image-model must name a model served by --codex-model"), "{error}");
        }
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn trusted_proxies_and_bounds() {
        let cfg = serve(
            &[
                "--trusted-proxy",
                "127.0.0.1",
                "--trusted-proxy",
                "::1",
                "--trusted-proxy",
                "127.0.0.1",
                "--client-ip-header",
                "CF-Connecting-IP",
            ],
            &no_env,
        );
        assert_eq!(cfg.trusted_proxies.len(), 2);
        assert_eq!(cfg.client_ip_header, ClientIpHeader::CfConnectingIp);
        assert_eq!(serve(&[], &no_env).client_ip_header, ClientIpHeader::ForwardedFor);
        assert!(parse(args(&["--trusted-proxy", "proxy.local"]), &no_env).is_err());
        assert!(parse(args(&["--client-ip-header", "x-real-ip"]), &no_env).is_err());
        // Huge values are refused in plain words, never wrapped or overflowed later.
        for (flag, value) in [
            ("--max-runs", "1025"),
            ("--max-body", "99999999999999"),
            ("--run-timeout", "18446744073709551615"),
            ("--lockout", "99999999999"),
            ("--max-image-bytes", "999999999999"),
            ("--output-tokens", "4294967295"),
        ] {
            let err = parse(args(&[flag, value]), &no_env).unwrap_err();
            assert!(err.contains(flag) && err.contains("at most"), "{flag}: {err}");
        }
        assert_eq!(serve(&["--max-runs", "1024"], &no_env).limits.max_runs, 1024);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_key_file_others_can_read() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_file("open", &format!("{KEY}{KEY}"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_key_file(&path).is_err());
        let _ = std::fs::remove_file(path);
    }
}
