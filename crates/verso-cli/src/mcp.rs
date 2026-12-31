//! `verso mcp`: an MCP server on stdin and stdout, with tools to create, read,
//! review and edit documents. It works on files directly, through [`ops`], and doesn't need the
//! daemon.
//!
//! stdout carries only the protocol. What the CLI would tell the user
//! ([`ops::Notice`]) goes to stderr. A warning about the author is in the result
//! too, as few clients show their user what is on stderr.

use anyhow::{Context, Result};
use rmcp::handler::server::common::schema_for_input;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::schemars::{self, JsonSchema};
use rmcp::service::{RequestContext, RoleServer, ServerInitializeError};
use rmcp::{ErrorData, ServerHandler, ServiceExt};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use verso_core::store::Store;

use crate::ops::{self, AnchorState, AnchorTarget, ErrorKind, Notice, NoticeKind};

/// How many blocks `read` returns, and how much of each, unless asked for more.
/// Together they keep a long document from filling an agent's context.
const DEFAULT_LIMIT: usize = 50;
const DEFAULT_MAX_BLOCK_CHARS: usize = 2000;

/// How many revisions `log` returns unless asked for more.
const DEFAULT_LOG_LIMIT: usize = 20;

/// The least characters of a comment's ID that `resolve` takes.
const MIN_ID_PREFIX: usize = 8;

/// The most characters of a block to show as a candidate in an error.
const MAX_CANDIDATE_CHARS: usize = 500;

/// How many operations' notices may wait to be written to stderr. More than
/// that wait only if the client doesn't read it, and are dropped.
const MAX_WAITING_NOTICES: usize = 100;

/// How long to wait, at the end, for notices to be written.
const LAST_NOTICES: Duration = Duration::from_secs(5);

const INSTRUCTIONS: &str = "Create, read, review and edit verso documents: Markdown files with a \
revision history, comments and suggestions. When the user asks for a document to keep or share, \
such as a memo, plan, spec, proposal or report, write it with `create`, even if they don't mention \
verso, unless they name another tool or format. Not for answers that belong in the chat, or for a \
code repo's own files, such as a README. A new document stays on this computer: share or push it \
only if the user asks. Call `read` to get a document's blocks, each with a token. Pass \
a block's token as `anchor`, or some of its text as `exact`, to `comment`, `suggest` or `edit`. \
`suggest` proposes a change for a person to decide on; `edit` changes the document and commits it, \
and so does `accept`. If a result has `author_warning`, tell the user. Call `guide` with topic `mcp` for more.";

/// Who changes, comments and decisions are by.
#[derive(Clone)]
pub(crate) struct Identity {
    /// `Name <email>`, if not the configured author.
    pub(crate) author: Option<String>,
    pub(crate) agent: ops::Agent<'static>,
    /// Leave out the notices that `--quiet` hides in other commands.
    pub(crate) quiet: bool,
}

impl Identity {
    fn by(&self) -> ops::By<'_> {
        ops::By {
            author: self.author.as_deref(),
            agent: self.agent,
        }
    }
}

/// Serve on stdin and stdout until stdin is closed.
pub(crate) async fn run(identity: Identity) -> Result<()> {
    // Now rather than on the first comment, which may be much later, and where
    // only the agent sees the error.
    if let Some(author) = &identity.author {
        ops::parse_author_string(author)?;
    }
    identity.agent.name()?;
    // On a thread of its own: a client that doesn't read stderr would otherwise
    // block the tools, once the pipe is full.
    let (notices, waiting) = sync_channel::<Vec<Notice>>(MAX_WAITING_NOTICES);
    let (done, all_written) = tokio::sync::oneshot::channel::<()>();
    let quiet = identity.quiet;
    std::thread::spawn(move || {
        for notices in waiting {
            crate::cli::show_notices(&notices, quiet);
        }
        drop(done);
    });
    let result = serve(Server {
        identity,
        notices,
        author_warning: Arc::default(),
    })
    .await;
    // The thread is done once nothing has the sending end any more.
    let _ = tokio::time::timeout(LAST_NOTICES, all_written).await;
    result
}

async fn serve(server: Server) -> Result<()> {
    let service = match server.serve(rmcp::transport::stdio()).await {
        Ok(service) => service,
        // The client left before it said anything.
        Err(ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
        Err(e) => return Err(e).context("could not start the MCP session"),
    };
    service.waiting().await.context("the MCP server failed")?;
    Ok(())
}

#[derive(Clone)]
struct Server {
    identity: Identity,
    /// To the thread that writes them to stderr.
    notices: SyncSender<Vec<Notice>>,
    /// The warning about the author that the current call gave. Each call has
    /// its own.
    author_warning: Arc<OnceLock<String>>,
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("verso", env!("CARGO_PKG_VERSION")))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = TOOLS.iter().map(ToolDef::describe).collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some(tool) = TOOLS.iter().find(|tool| tool.name == request.name) else {
            let message = format!("unknown tool: {}", request.name);
            return Err(ErrorData::invalid_params(message, None));
        };
        let server = Server {
            author_warning: Arc::default(),
            ..self.clone()
        };
        let author_warning = server.author_warning.clone();
        let arguments = request.arguments.unwrap_or_default();
        // The operations wait for file locks, so not on the async threads.
        let result = tokio::task::spawn_blocking(move || (tool.call)(&server, arguments))
            .await
            .unwrap_or_else(|e| Err(ToolError::new(ErrorKind::Other, format!("{e}"))));
        let result = match author_warning.get() {
            Some(warning) => result.map(|result| with_author_warning(result, warning)),
            None => result,
        };
        Ok(result.unwrap_or_else(ToolError::into_result).into())
    }
}

type ToolResult = std::result::Result<CallToolResult, ToolError>;

struct ToolDef {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    effect: Effect,
    schema: fn() -> Arc<JsonObject>,
    call: fn(&Server, JsonObject) -> ToolResult,
}

/// What a tool changes. Clients are told, so that they can ask for approval.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Effect {
    /// Nothing.
    Reads,
    /// It adds a document, comment or suggestion.
    Adds,
    /// The state of a comment or suggestion, which no tool can change back.
    Decides,
    /// The document's text.
    Edits,
}

const TOOLS: &[ToolDef] = &[
    ToolDef {
        name: "create",
        title: "Create a document",
        description: "Create a verso document: a Markdown file with a revision history. With \
            `text`, writes that to a new file. Without, starts tracking the Markdown file that \
            is already at `path`, keeping its text. Never overwrites: fails if there is already \
            a document, or with `text`, a file. Makes missing directories. The result has the \
            absolute `path`: tell the user where the document is. It stays on this machine until \
            someone runs `verso share` or `verso push`, which is for the user to ask for. If \
            `modified` is true, another program changed the file meanwhile: `read` it.",
        effect: Effect::Adds,
        schema: schema::<CreateArgs>,
        call: |server, args| server.create(parse(args)?),
    },
    ToolDef {
        name: "guide",
        title: "Read the verso guide",
        description: "Get short workflow notes on a topic, or the list of topics without one. \
            Topic `mcp` is about these tools; the others are written for the `verso` command line.",
        effect: Effect::Reads,
        schema: schema::<GuideArgs>,
        call: |_, args| guide(parse(args)?),
    },
    ToolDef {
        name: "read",
        title: "Read a document",
        description: "Read a verso document, uncommitted changes included, as a list of blocks \
            (headings, paragraphs, list items, code blocks, table rows). Each has a `token`, to \
            pass as `anchor` to `comment`, `suggest` or `edit`; it changes when the block's text does. \
            Returns at most 50 blocks of at most 2000 characters each unless `limit` and \
            `max_block_chars` say otherwise. If `next_offset` is in the result, there is more: \
            pass it as `offset`. A block with `cut: true` is longer than its `text`. \
            `modified` says whether the text has uncommitted changes.",
        effect: Effect::Reads,
        schema: schema::<ReadArgs>,
        call: |server, args| server.read(parse(args)?),
    },
    ToolDef {
        name: "status",
        title: "Document status",
        description: "Get a document's HEAD revision, whether its text has uncommitted changes, \
            and how many open comment threads and pending suggestions it has.",
        effect: Effect::Reads,
        schema: schema::<StatusArgs>,
        call: |server, args| server.status(parse(args)?),
    },
    ToolDef {
        name: "comment",
        title: "Comment on a document",
        description: "Add a comment. Pass at most one of `anchor` (a block), `exact` (some text) \
            and `reply_to` (a comment); with none, the comment is on the whole document. `anchor` \
            and `exact` are refused while the document has uncommitted changes. The document's \
            text doesn't change. Comments stay on this machine until someone runs `verso push`, \
            unless the verso daemon is syncing the document, which shares them with everyone who \
            has access to it.",
        effect: Effect::Adds,
        schema: schema::<CommentArgs>,
        call: |server, args| server.comment(parse(args)?),
    },
    ToolDef {
        name: "suggest",
        title: "Suggest a change",
        description: "Suggest replacing some text of the document's last committed revision, for \
            a person to accept or reject. Pass exactly one of `anchor` (a block) and `exact` \
            (some text); just that text is replaced. An empty `replacement` suggests a deletion. \
            A block's text has no list marker, task checkbox or code fence, so leave them out of \
            the replacement too. If `read` gave the block with `cut: true`, `anchor` still \
            replaces all of it: read the whole block first, or use `exact`. The document's text \
            doesn't change. Suggestions stay on this \
            machine until someone runs `verso push`, unless the verso daemon is syncing the \
            document, which shares them with everyone who has access to it.",
        effect: Effect::Adds,
        schema: schema::<SuggestArgs>,
        call: |server, args| server.suggest(parse(args)?),
    },
    ToolDef {
        name: "list_annotations",
        title: "List comments and suggestions",
        description: "List a document's open comment threads and pending suggestions, with their \
            IDs. `exact` is the text one is on; a thread without it is on the whole document. \
            `token` is that of the block it starts in, as in `read`, and `line` its line, both \
            in the committed text (`head`); they are left out if it isn't known where it is now. \
            `anchor_state` is `attached`, `stale` (the text has changed since) or `orphaned` (it \
            can't be found any more). For those two, `exact` is the text as it was before that.",
        effect: Effect::Reads,
        schema: schema::<ListAnnotationsArgs>,
        call: |server, args| server.list_annotations(parse(args)?),
    },
    ToolDef {
        name: "edit",
        title: "Edit a document",
        description: "Change the document's text and commit it as one revision. Use `suggest` \
            instead to let a person decide. Takes up to 100 `edits`: all are applied, or, if any \
            can't be, none. Each has a `replacement` and exactly one of `anchor` (a block) and \
            `exact` (some text); just that text is replaced, and an empty `replacement` deletes \
            it. All are found in the text before any change, and they can't overlap. A block's \
            text has no list marker, task checkbox or code fence; to delete those too, use \
            `exact` with them. If `read` gave a block with `cut: true`, `anchor` still replaces \
            all of it. With `dry_run`, nothing changes and the result has the `diff`. \
            `anchor_changes` lists the comments and suggestions that this makes `stale` or \
            `orphaned`: replace less of the text, or reply to the comments to say what happened \
            to it. Refused \
            while the document has uncommitted changes. If the verso daemon is syncing the \
            document, the commit is pushed automatically to everyone who has access to it, unless \
            the document's config has `auto_push = false`; otherwise it stays on this machine \
            until someone runs `verso push`. If some edits fail, the error lists them in `edits`, \
            with `candidates` to correct them.",
        effect: Effect::Edits,
        schema: schema::<EditArgs>,
        call: |server, args| server.edit(parse(args)?),
    },
    ToolDef {
        name: "accept",
        title: "Accept a suggestion",
        description: "Apply a pending suggestion to the document's text and commit it as one \
            revision. Other pending suggestions on the same text become `not_applicable`, and \
            `anchor_changes` lists the others that this makes `stale` or `orphaned`. Refused \
            while the document has uncommitted changes. Records who accepted it. If the verso \
            daemon is syncing the document, the commit is pushed automatically to everyone who \
            has access to it, unless the document's config has `auto_push = false`; otherwise it \
            stays on this machine until someone runs `verso push`.",
        effect: Effect::Edits,
        schema: schema::<AcceptArgs>,
        call: |server, args| server.accept(parse(args)?),
    },
    ToolDef {
        name: "reject",
        title: "Reject a suggestion",
        description: "Reject a pending suggestion, with a reason if you have one. Records who \
            rejected it, and can't be undone. The document's text doesn't change. This stays on \
            this machine until someone runs `verso push`, unless the verso daemon is syncing the \
            document, which shares it with everyone who has access to it.",
        effect: Effect::Decides,
        schema: schema::<RejectArgs>,
        call: |server, args| server.reject(parse(args)?),
    },
    ToolDef {
        name: "resolve",
        title: "Resolve a comment",
        description: "Mark a comment thread as resolved, by the ID of its first comment, once \
            what it asks for is done. The ID of a reply is refused. The document's text doesn't change. This stays on this \
            machine until someone runs `verso push`, unless the verso daemon is syncing the \
            document, which shares it with everyone who has access to it.",
        effect: Effect::Decides,
        schema: schema::<ResolveArgs>,
        call: |server, args| server.resolve(parse(args)?),
    },
    ToolDef {
        name: "log",
        title: "Revision history",
        description: "List a document's revisions, newest first: from HEAD back. After a merge, \
            those of both sides are interleaved. Returns at most 20 unless `limit` says \
            otherwise; `remaining_revisions` is how many more there are.",
        effect: Effect::Reads,
        schema: schema::<LogArgs>,
        call: |server, args| server.log(parse(args)?),
    },
];

impl ToolDef {
    fn describe(&self) -> Tool {
        let annotations = ToolAnnotations::with_title(self.title)
            .read_only(self.effect == Effect::Reads)
            .destructive(matches!(self.effect, Effect::Decides | Effect::Edits))
            .open_world(false);
        Tool::new(self.name, self.description, (self.schema)())
            .with_title(self.title)
            .with_annotations(annotations)
    }
}

// ---------------------------------------------------------------------------
// Arguments
// ---------------------------------------------------------------------------

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. `~` isn't expanded.
    path: String,
    /// The whole text of the new document, in Markdown. Leave out to start tracking a file that exists.
    text: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GuideArgs {
    /// The topic. Leave out to list the topics.
    topic: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. Or the share URL of a document that is already on this machine.
    path: String,
    /// How many blocks to skip. With `grep`, of those that match.
    offset: Option<usize>,
    /// The most blocks to return. Default: 50.
    #[schemars(range(min = 1))]
    limit: Option<usize>,
    /// The most characters of each block to return. Default: 2000.
    max_block_chars: Option<usize>,
    /// Return only blocks that contain this text, ignoring case and differences in whitespace. Not a regular expression.
    grep: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. Or the share URL of a document that is already on this machine.
    path: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CommentArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. Or the share URL of a document that is already on this machine.
    path: String,
    /// The comment, in Markdown.
    text: String,
    /// Token of the block to comment on, from `read`.
    anchor: Option<String>,
    /// Text to comment on, copied from the document's Markdown. It must occur exactly once, unless `occurrence` is given. Only whitespace may differ.
    exact: Option<String>,
    /// Which match of `exact` is meant, if there are several. The first is 1.
    #[schemars(range(min = 1))]
    occurrence: Option<usize>,
    /// ID, or unique prefix of it, of the comment to reply to. A reply doesn't reopen a resolved thread.
    reply_to: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SuggestArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. Or the share URL of a document that is already on this machine.
    path: String,
    /// The new text. Empty to suggest a deletion.
    replacement: String,
    /// Token of the block to replace, from `read`.
    anchor: Option<String>,
    /// Text to replace, copied from the document's Markdown. It must occur exactly once, unless `occurrence` is given. Only whitespace may differ.
    exact: Option<String>,
    /// Which match of `exact` is meant, if there are several. The first is 1.
    #[schemars(range(min = 1))]
    occurrence: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListAnnotationsArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. Or the share URL of a document that is already on this machine.
    path: String,
    /// Also list resolved and deleted comments, and suggestions already decided. Default: false.
    include_closed: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. Or the share URL of a document that is already on this machine.
    path: String,
    /// The edits, at most 100.
    #[schemars(length(min = 1, max = 100))]
    edits: Vec<EditArg>,
    /// What was changed and why, for the revision history.
    message: Option<String>,
    /// The `head` that `read` returned. If given, the edits fail if there is a newer revision.
    base: Option<String>,
    /// Change nothing, and return the diff and `anchor_changes`. Default: false.
    dry_run: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
struct EditArg {
    /// Token of the block to replace, from `read`.
    anchor: Option<String>,
    /// Text to replace, copied from the document's Markdown. It must occur exactly once, unless `occurrence` is given. Only whitespace may differ.
    exact: Option<String>,
    /// Which match of `exact` is meant, if there are several. The first is 1.
    #[schemars(range(min = 1))]
    occurrence: Option<usize>,
    /// The new text. Empty to delete the text.
    replacement: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AcceptArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. Or the share URL of a document that is already on this machine.
    path: String,
    /// ID of the suggestion, or at least its first 8 characters.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RejectArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. Or the share URL of a document that is already on this machine.
    path: String,
    /// ID of the suggestion, or at least its first 8 characters.
    id: String,
    /// Why, for whoever made the suggestion.
    reason: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ResolveArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. Or the share URL of a document that is already on this machine.
    path: String,
    /// ID of the thread's first comment, not of a reply, or at least the first 8 characters of it.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LogArgs {
    /// Path of the .md file: absolute, or relative to the server's working directory. Or the share URL of a document that is already on this machine.
    path: String,
    /// The most revisions to return. Default: 20.
    #[schemars(range(min = 1))]
    limit: Option<usize>,
}

/// The JSON Schema of a tool's arguments, in the plain form all clients accept:
/// an optional argument is one that isn't in `required`, without `null` as a
/// second type, and there is no `format` such as `uint`, which isn't a standard one.
fn schema<T: JsonSchema + 'static>() -> Arc<JsonObject> {
    let schema = schema_for_input::<T>().expect("arguments are an object");
    let mut schema = Arc::unwrap_or_clone(schema);
    simplify_properties(&mut schema);
    Arc::new(schema)
}

fn simplify_properties(schema: &mut JsonObject) {
    let properties = schema.get_mut("properties").and_then(Value::as_object_mut);
    for property in properties.into_iter().flat_map(|p| p.values_mut()) {
        let Some(property) = property.as_object_mut() else {
            continue;
        };
        property.remove("format");
        if let Some(Value::Array(types)) = property.get_mut("type") {
            types.retain(|t| t != "null");
            if let [only] = types.as_slice() {
                let only = only.clone();
                property.insert("type".to_string(), only);
            }
        }
        if let Some(items) = property.get_mut("items").and_then(Value::as_object_mut) {
            simplify_properties(items);
        }
    }
}

fn parse<T: DeserializeOwned>(arguments: JsonObject) -> std::result::Result<T, ToolError> {
    serde_json::from_value(Value::Object(arguments))
        .map_err(|e| invalid(format!("invalid arguments: {e}")))
}

/// What `anchor`, or `exact` with `occurrence`, points at.
fn target(
    anchor: Option<String>,
    exact: Option<String>,
    occurrence: Option<usize>,
) -> std::result::Result<Option<AnchorTarget>, ToolError> {
    if occurrence.is_some() && exact.is_none() {
        return Err(invalid("`occurrence` needs `exact`"));
    }
    match (anchor, exact) {
        (Some(_), Some(_)) => Err(invalid("pass only one of `anchor` and `exact`")),
        (Some(token), None) => Ok(Some(AnchorTarget::Token(token))),
        (None, Some(text)) => Ok(Some(AnchorTarget::Quote { text, occurrence })),
        (None, None) => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

fn guide(args: GuideArgs) -> ToolResult {
    let text = crate::guide::text(args.topic.as_deref()).map_err(|e| invalid(format!("{e:#}")))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

impl Server {
    fn open(&self, path: &str) -> std::result::Result<Store, ToolError> {
        Ok(self.open_at(path)?.0)
    }

    /// [`Server::open`], also returning the revision that `path` names if it is a
    /// share URL. It is `HEAD` now; what commits must check that it still is.
    fn open_at(&self, path: &str) -> std::result::Result<(Store, Option<String>), ToolError> {
        if crate::cli::is_verso_url(path) {
            return self.finish(ops::open_shared(path));
        }
        self.finish(ops::open(Path::new(path)).map(|store| ops::Outcome {
            value: (store, None),
            notices: Vec::new(),
        }))
    }

    /// Have an operation's notices written to stderr, and unwrap its result.
    fn finish<T>(&self, result: ops::OpResult<T>) -> std::result::Result<T, ToolError> {
        let (mut notices, result) = match result {
            Ok(outcome) => (outcome.notices, Ok(outcome.value)),
            Err(e) => (
                e.notices,
                Err(ToolError {
                    code: e.kind,
                    // With failed edits, it repeats all of their messages.
                    message: match e.failed_edits.len() {
                        0 => format!("{:#}", e.cause),
                        1 => "1 edit can't be applied, so nothing was changed".to_string(),
                        n => format!("{n} edits can't be applied, so nothing was changed"),
                    },
                    candidates: e.candidates,
                    failed_edits: e.failed_edits,
                }),
            ),
        };
        // `read` says so in its result, each time.
        notices.retain(|notice| notice.kind != NoticeKind::Uncommitted);
        if let Some(warning) = notices.iter().find(|n| n.kind == NoticeKind::Author) {
            let _ = self.author_warning.set(warning.message.clone());
        }
        if !notices.is_empty() {
            let _ = self.notices.try_send(notices);
        }
        result
    }

    fn create(&self, args: CreateArgs) -> ToolResult {
        let path = Path::new(&args.path);
        // As a path, a URL would become directories.
        if args.path.contains("://") || path.extension().is_none_or(|ext| ext != "md") {
            return Err(invalid("`path` must be that of a .md file"));
        }
        // `~` or `~user` would become a directory of that name.
        if args.path.starts_with('~') && path.components().count() > 1 {
            return Err(invalid("`~` isn't expanded: pass an absolute `path`"));
        }
        if args
            .text
            .as_ref()
            .is_some_and(|text| text.trim().is_empty())
        {
            return Err(invalid("`text` is empty"));
        }
        // An empty document is hardly what was meant.
        if args.text.is_none() && !path.exists() {
            let message = format!("there is no file at {}: pass its `text`", path.display());
            return Err(invalid(message));
        }
        let by = self.identity.by();
        reply(&self.finish(ops::new_document(path, args.text.as_deref(), by))?)
    }

    fn read(&self, args: ReadArgs) -> ToolResult {
        #[derive(Serialize)]
        struct Page {
            #[serde(flatten)]
            document: ops::Document,
            /// How many blocks there are after these.
            remaining_blocks: usize,
            #[serde(skip_serializing_if = "Option::is_none")]
            next_offset: Option<usize>,
        }

        if args.limit == Some(0) {
            // `next_offset` would never get any further.
            return Err(invalid("`limit` must be at least 1"));
        }
        let store = self.open(&args.path)?;
        let options = ops::ReadOptions {
            grep: args.grep.as_deref(),
            offset: args.offset.unwrap_or(0),
            limit: Some(args.limit.unwrap_or(DEFAULT_LIMIT)),
            max_block_chars: Some(args.max_block_chars.unwrap_or(DEFAULT_MAX_BLOCK_CHARS)),
        };
        let document = self.finish(ops::read(&store, &options))?;
        let end = options.offset.saturating_add(document.blocks.len());
        let remaining_blocks = document.matching_blocks.saturating_sub(end);
        reply(&Page {
            document,
            remaining_blocks,
            next_offset: (remaining_blocks > 0).then_some(end),
        })
    }

    fn status(&self, args: StatusArgs) -> ToolResult {
        let store = self.open(&args.path)?;
        let status = self.finish(ops::review_status(&store))?;
        reply(&json!({
            "head": status.head,
            "modified": status.modified,
            "open_comments": status.open_threads,
            "pending_suggestions": status.pending_suggestions,
        }))
    }

    fn comment(&self, args: CommentArgs) -> ToolResult {
        if args.text.trim().is_empty() {
            return Err(invalid("`text` is empty"));
        }
        let target = target(args.anchor, args.exact, args.occurrence)?;
        if let Some(id) = &args.reply_to {
            if target.is_some() {
                let message = "a reply can't have an `anchor` or `exact`: it is on the text its \
                    thread is on";
                return Err(invalid(message));
            }
            // It would be a prefix of every ID.
            if id.trim().is_empty() {
                return Err(invalid("`reply_to` is empty"));
            }
        }
        let store = self.open(&args.path)?;
        let new = ops::NewComment {
            body: &args.text,
            target,
            reply_to: args.reply_to.as_deref(),
            author: self.identity.author.as_deref(),
            timestamp: None,
        };
        let comment = self.finish(ops::add_comment(&store, new, self.identity.agent))?;
        reply(&CommentView::new(comment))
    }

    fn suggest(&self, args: SuggestArgs) -> ToolResult {
        let target = target(args.anchor, args.exact, args.occurrence)?
            .ok_or_else(|| invalid("pass `anchor` or `exact`, for the text to replace"))?;
        let store = self.open(&args.path)?;
        let suggestion = self.finish(ops::create_suggestion(
            &store,
            &target,
            &args.replacement,
            self.identity.author.as_deref(),
            self.identity.agent,
        ))?;
        reply(&SuggestionView::new(suggestion))
    }

    fn list_annotations(&self, args: ListAnnotationsArgs) -> ToolResult {
        #[derive(Serialize)]
        struct ThreadView {
            #[serde(flatten)]
            comment: CommentView,
            #[serde(flatten)]
            location: Option<ops::Location>,
            replies: Vec<CommentView>,
        }

        #[derive(Serialize)]
        struct LocatedSuggestion {
            #[serde(flatten)]
            suggestion: SuggestionView,
            #[serde(flatten)]
            location: Option<ops::Location>,
        }

        let store = self.open(&args.path)?;
        let all = args.include_closed.unwrap_or(false);
        let annotations = self.finish(ops::list_annotations(&store, all))?;
        let mut locations = annotations.locations;
        let threads: Vec<ThreadView> = annotations
            .threads
            .into_iter()
            .map(|thread| ThreadView {
                location: locations.remove(&thread.comment.id),
                comment: CommentView::new(thread.comment),
                replies: thread.replies.into_iter().map(CommentView::new).collect(),
            })
            .collect();
        let suggestions: Vec<LocatedSuggestion> = annotations
            .suggestions
            .into_iter()
            .map(|suggestion| LocatedSuggestion {
                location: locations.remove(&suggestion.id),
                suggestion: SuggestionView::new(suggestion),
            })
            .collect();
        reply(&json!({
            "head": annotations.head,
            "threads": threads,
            "suggestions": suggestions,
        }))
    }

    fn edit(&self, args: EditArgs) -> ToolResult {
        if args.edits.is_empty() {
            return Err(invalid("`edits` is empty"));
        }
        let edits: Vec<ops::BatchEdit> = args
            .edits
            .into_iter()
            .map(|edit| ops::BatchEdit {
                anchor: edit.anchor,
                exact: edit.exact,
                occurrence: edit.occurrence,
                replacement: edit.replacement,
            })
            .collect();
        let (store, named) = self.open_at(&args.path)?;
        let options = ops::ApplyOptions {
            base: args.base.as_deref(),
            expected_head: named.as_deref(),
            message: args.message.as_deref().filter(|m| !m.trim().is_empty()),
            dry_run: args.dry_run.unwrap_or(false),
        };
        let by = self.identity.by();
        reply(&self.finish(ops::apply_edits(&store, &edits, options, by))?)
    }

    fn accept(&self, args: AcceptArgs) -> ToolResult {
        let (store, named) = self.open_at(&args.path)?;
        let by = self.identity.by();
        let accepted = ops::accept_suggestion(&store, &args.id, named.as_deref(), by);
        let accepted = self.finish(accepted)?;
        let mut result = json!({
            "suggestion": SuggestionView::new(accepted.suggestion),
            "not_applicable": accepted.not_applicable,
            "anchor_changes": accepted.anchor_changes,
        });
        if let Some(commit) = accepted.commit {
            result["committed"] = json!(commit.committed);
            result["rev_id"] = json!(commit.rev_id);
        }
        reply(&result)
    }

    fn reject(&self, args: RejectArgs) -> ToolResult {
        let store = self.open(&args.path)?;
        let by = self.identity.by();
        let rejected = ops::reject_suggestion(&store, &args.id, args.reason.as_deref(), by);
        reply(&SuggestionView::new(self.finish(rejected)?))
    }

    fn resolve(&self, args: ResolveArgs) -> ToolResult {
        // As for suggestions. A shorter one could be of another comment.
        if args.id.len() < MIN_ID_PREFIX {
            let message = format!("`id` is too short (minimum {MIN_ID_PREFIX} characters)");
            return Err(invalid(message));
        }
        let store = self.open(&args.path)?;
        let resolved = ops::resolve_thread(&store, &args.id, self.identity.by());
        reply(&CommentView::new(self.finish(resolved)?))
    }

    fn log(&self, args: LogArgs) -> ToolResult {
        let limit = args.limit.unwrap_or(DEFAULT_LOG_LIMIT);
        if limit == 0 {
            return Err(invalid("`limit` must be at least 1"));
        }
        let store = self.open(&args.path)?;
        let log = self.finish(ops::log(&store, Some(limit)))?;
        let revisions: Vec<RevisionView> = log.entries.into_iter().map(RevisionView::new).collect();
        reply(&json!({ "revisions": revisions, "remaining_revisions": log.remaining }))
    }
}

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

fn reply(value: &impl Serialize) -> ToolResult {
    match serde_json::to_value(value) {
        Ok(value) => Ok(CallToolResult::structured(value)),
        Err(e) => Err(ToolError::new(ErrorKind::Other, format!("{e}"))),
    }
}

/// Add `author_warning` to the object that a tool returned.
fn with_author_warning(result: CallToolResult, warning: &str) -> CallToolResult {
    match result.structured_content {
        Some(Value::Object(mut fields)) => {
            fields.insert("author_warning".to_string(), json!(warning));
            CallToolResult::structured(Value::Object(fields))
        }
        _ => result,
    }
}

/// The text that a comment or suggestion is on, and the text around it.
#[derive(Serialize)]
struct Quote {
    #[serde(skip_serializing_if = "Option::is_none")]
    exact: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    suffix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    anchor_state: Option<AnchorState>,
}

impl Quote {
    fn new(anchor: Option<&Value>, anchor_state: Option<AnchorState>) -> Self {
        let field = |name| anchor?.get(name)?.as_str().map(String::from);
        Quote {
            exact: field("exact"),
            prefix: field("prefix"),
            suffix: field("suffix"),
            anchor_state,
        }
    }
}

/// A comment, with the names that the `comment` tool uses.
#[derive(Serialize)]
struct CommentView {
    id: String,
    status: String,
    author: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at: Option<String>,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
    #[serde(flatten)]
    quote: Quote,
}

impl CommentView {
    fn new(comment: ops::CommentInfo) -> Self {
        CommentView {
            quote: Quote::new(comment.anchor.as_ref(), comment.anchor_state),
            id: comment.id,
            status: comment.status,
            author: comment.author,
            created_at: comment.created_at,
            text: comment.body,
            reply_to: comment.parent_comment_id,
        }
    }
}

#[derive(Serialize)]
struct SuggestionView {
    id: String,
    status: String,
    author: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_at: Option<String>,
    #[serde(flatten)]
    quote: Quote,
    replacement: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rejection_reason: Option<String>,
}

impl SuggestionView {
    fn new(suggestion: ops::SuggestionInfo) -> Self {
        SuggestionView {
            quote: Quote::new(suggestion.anchor.as_ref(), suggestion.anchor_state),
            id: suggestion.id,
            status: suggestion.status,
            author: suggestion.author,
            created_at: suggestion.created_at,
            replacement: suggestion.replacement,
            rejection_reason: suggestion.rejection_reason,
        }
    }
}

/// A revision in `log`.
#[derive(Serialize)]
#[serde(untagged)]
enum RevisionView {
    Readable {
        rev_id: String,
        parents: Vec<String>,
        author: String,
        created_at: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Unreadable {
        rev_id: String,
        error: String,
    },
}

impl RevisionView {
    fn new(entry: ops::LogEntry) -> Self {
        match entry {
            ops::LogEntry::Readable { revision, author } => RevisionView::Readable {
                rev_id: revision.rev_id,
                parents: revision.parents,
                author,
                created_at: revision.created_at,
                message: revision.message,
            },
            ops::LogEntry::Unreadable { rev_id, error } => {
                RevisionView::Unreadable { rev_id, error }
            }
        }
    }
}

struct ToolError {
    code: ErrorKind,
    message: String,
    candidates: Vec<ops::Candidate>,
    /// For `edit`: the edits that can't be applied.
    failed_edits: Vec<ops::FailedEdit>,
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new(ErrorKind::InvalidInput, message)
}

impl ToolError {
    fn new(code: ErrorKind, message: impl Into<String>) -> Self {
        ToolError {
            code,
            message: message.into(),
            candidates: Vec::new(),
            failed_edits: Vec::new(),
        }
    }

    /// What to do about it with these tools, as the messages are written for the
    /// command line.
    fn hint(&self) -> Option<&'static str> {
        Some(match self.code {
            ErrorKind::DirtyWorkingCopy => {
                "They may be a person's unfinished work: ask the user to run `verso commit`, or to \
                 undo them. Until then, `suggest` works on text that is already committed, and \
                 `comment` without `anchor` and `exact`."
            }
            ErrorKind::NoMatch => {
                "Call `read` for the current text and tokens, or `list_annotations` for the IDs of \
                 comments and suggestions."
            }
            ErrorKind::Ambiguous => match self.candidates.first() {
                Some(ops::Candidate {
                    occurrence: Some(_),
                    ..
                }) => {
                    "Call again with the same `exact` and the `occurrence` of the match you mean, \
                     or with a longer `exact`. A candidate's `token` is for its whole block, not \
                     just the match."
                }
                Some(_) => {
                    "The number of identical blocks has changed. Pass the token of the one you \
                     mean, from `candidates`, as `anchor`."
                }
                None => {
                    "If it is the ID, pass more of it. If it is a suggestion's text, `reject` the \
                     suggestion and `suggest` again."
                }
            },
            ErrorKind::AlreadyExists => {
                "Nothing was changed. If it is a document, use `read` and `edit`. If it is a file \
                 that isn't one yet, call `create` without `text` to track it, or pass another \
                 `path`. If a document's .md file is gone, ask the user to restore it."
            }
            ErrorKind::NoAuthor => {
                "The user can also start the server with `--author \"Name <email>\"`."
            }
            ErrorKind::EditsFailed => {
                "Correct the edits listed in `edits`, then send all of them again. `index` counts \
                 from 0."
            }
            ErrorKind::HeadMoved => {
                "Call `read` for the current text, tokens and `head`, with no revision in \
                 the URL if `path` is one."
            }
            ErrorKind::StaleAnchor | ErrorKind::OrphanedAnchor => {
                "Its text has changed since. `reject` it, and `suggest` again if it still applies."
            }
            ErrorKind::Busy | ErrorKind::WorkingCopyChanged => "Try again.",
            _ => return None,
        })
    }

    fn into_result(self) -> CallToolResult {
        CallToolResult::structured_error(json!({ "error": self.into_json() }))
    }

    fn into_json(mut self) -> Value {
        for candidate in &mut self.candidates {
            if let Some((end, _)) = candidate.text.char_indices().nth(MAX_CANDIDATE_CHARS) {
                candidate.text.truncate(end);
                candidate.text.push('…');
            }
        }
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(hint) = self.hint() {
            error["hint"] = json!(hint);
        }
        if !self.candidates.is_empty() {
            error["candidates"] = json!(self.candidates);
        }
        if !self.failed_edits.is_empty() {
            let edits = self.failed_edits.into_iter().map(|edit| {
                let index = edit.index;
                let mut error = ToolError {
                    candidates: edit.candidates,
                    ..ToolError::new(edit.kind, edit.message)
                }
                .into_json();
                error["index"] = json!(index);
                error
            });
            error["edits"] = edits.collect();
        }
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verso_core::edit::MAX_EDITS;

    #[test]
    fn schemas_are_plain() {
        for tool in TOOLS {
            let schema = (tool.schema)();
            assert_plain(&Value::Object((*schema).clone()), tool.name);
        }
    }

    fn assert_plain(schema: &Value, of: &str) {
        assert_eq!(schema["type"], "object", "{of}");
        assert_eq!(schema["additionalProperties"], false, "{of}");
        for (name, property) in schema["properties"].as_object().unwrap() {
            let what = format!("{of}.{name}");
            assert!(property["type"].is_string(), "{what}: {property}");
            assert!(property.get("format").is_none(), "{what}: {property}");
            assert!(property["description"].is_string(), "{what}: {property}");
            if property["type"] == "array" {
                assert_plain(&property["items"], &what);
            }
        }
    }

    /// The defaults are also in text that can't use the constants.
    #[test]
    fn descriptions_give_the_defaults() {
        let read = TOOLS.iter().find(|tool| tool.name == "read").unwrap();
        let blocks = format!("at most {DEFAULT_LIMIT} blocks");
        let chars = format!("at most {DEFAULT_MAX_BLOCK_CHARS} characters");
        assert!(read.description.contains(&blocks));
        assert!(read.description.contains(&chars));

        let schema = (read.schema)();
        let argument = |name: &str| schema["properties"][name]["description"].to_string();
        assert!(argument("limit").contains(&format!("Default: {DEFAULT_LIMIT}.")));
        assert!(argument("max_block_chars").contains(&format!("{DEFAULT_MAX_BLOCK_CHARS}.")));

        let log = TOOLS.iter().find(|tool| tool.name == "log").unwrap();
        let revisions = format!("at most {DEFAULT_LOG_LIMIT} unless");
        assert!(log.description.contains(&revisions));
        let limit = (log.schema)()["properties"]["limit"]["description"].to_string();
        assert!(limit.contains(&format!("Default: {DEFAULT_LOG_LIMIT}.")));

        let edit = TOOLS.iter().find(|tool| tool.name == "edit").unwrap();
        assert!(edit
            .description
            .contains(&format!("up to {MAX_EDITS} `edits`")));
        assert_eq!(
            (edit.schema)()["properties"]["edits"]["maxItems"],
            MAX_EDITS
        );
    }

    /// Another program moves HEAD between looking up the URL and taking the lock.
    #[test]
    fn commits_check_the_revision_in_a_share_url_again() {
        use verso_core::store::RemoteConfig;
        const URL: &str = "https://verso.example";
        const NO_AGENT: ops::Agent = ops::Agent(None);
        let server = Server {
            identity: Identity {
                author: None,
                agent: NO_AGENT,
                quiet: true,
            },
            notices: sync_channel(MAX_WAITING_NOTICES).0,
            author_warning: Arc::default(),
        };
        for tool in ["edit", "accept"] {
            let (_dir, store) = ops::tests::doc("one\n\ntwo\n");
            let other = store.read_head().unwrap().unwrap();
            let file = store.working_copy_path();
            std::fs::write(&file, "one\n").unwrap();
            ops::commit(&store, None, NO_AGENT).unwrap();
            let head = store.read_head().unwrap().unwrap();
            let doc_id = format!("doc-{tool}");
            let mut config = store.read_config().unwrap();
            let remote = RemoteConfig {
                url: URL.to_string(),
                doc_id: doc_id.clone(),
                ..Default::default()
            };
            config.remotes.insert("origin".to_string(), remote);
            store.write_config(&config).unwrap();
            crate::index::upsert(&file, "doc", Some(&doc_id), Some(URL));
            let target = AnchorTarget::Line(1);
            let made = ops::create_suggestion(&store, &target, "ONE", None, NO_AGENT).unwrap();

            let mut args = json!({ "path": format!("{URL}/d/{doc_id}?rev={head}") });
            if tool == "edit" {
                args["edits"] = json!([{ "exact": "one", "replacement": "1" }]);
            } else {
                args["id"] = json!(made.value.id);
            }
            let _guard = ops::outside_edit::before_each_write({
                let other = other.clone();
                move |store| {
                    std::fs::write(store.working_copy_path(), "one\n\ntwo\n").unwrap();
                    store.write_head(&other).unwrap();
                }
            });
            let call = TOOLS.iter().find(|t| t.name == tool).unwrap().call;
            let error = call(&server, args.as_object().unwrap().clone()).err();
            let error = error.unwrap_or_else(|| panic!("{tool} succeeded"));
            assert_eq!(
                error.code,
                ErrorKind::HeadMoved,
                "{tool}: {}",
                error.message
            );
            assert!(error.message.contains("no longer"), "{}", error.message);
            assert_eq!(store.read_head().unwrap(), Some(other));
            assert_eq!(store.read_working_copy().unwrap(), "one\n\ntwo\n");
        }
    }

    #[test]
    fn long_candidates_are_cut() {
        let mut error = ToolError::new(ErrorKind::NoMatch, "no");
        error.candidates.push(ops::Candidate {
            token: Some("3f9a12cd".to_string()),
            occurrence: None,
            line: 1,
            text: "é".repeat(MAX_CANDIDATE_CHARS + 1),
        });
        let result = error.into_result().structured_content.unwrap();
        let text = result["error"]["candidates"][0]["text"].as_str().unwrap();
        assert_eq!(text.chars().count(), MAX_CANDIDATE_CHARS + 1);
        assert!(text.ends_with("é…"));
    }
}
