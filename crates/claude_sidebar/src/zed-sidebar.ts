// zed-sidebar-extension-version: 2
/**
 * Connects pi to the Claude sidebar of Zed. Zed puts this file in pi's
 * extensions folder and replaces it when it brings a newer one; your own
 * changes to it are lost then.
 *
 * While pi runs in its terminal UI, it keeps `<agent dir>/zed/running/<pid>.json`
 * up to date with the session, its folder, what pi does, its model and its
 * commands, which the sidebar shows. It takes the messages the sidebar's
 * message box leaves in `<agent dir>/zed/inbox/<pid>/` and hands them to pi.
 * In a Zed tab (`ZED_PI_BOX`) the box takes the place of pi's input line and
 * footer: the input line shows only while it has text, the footer not at all.
 * In pi's other modes (print, JSON, RPC) it does nothing.
 */
import { CustomEditor, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { execFileSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

const FORMAT = 1;
const INBOX_POLL_MS = 300;
/** A message older than this when pi first sees it was left for an earlier pi. */
const MESSAGE_MAX_AGE_MS = 30_000;
const IMAGE_TYPES: Record<string, string> = {
	".png": "image/png",
	".jpg": "image/jpeg",
	".jpeg": "image/jpeg",
	".gif": "image/gif",
	".webp": "image/webp",
};
/**
 * pi's own commands, which the extension runs for the box ("zed"): these
 * through its API, the ones below as if typed into pi's input line, where pi
 * shows their pickers in its place. Version 1 listed those as "pi", which the
 * box turns down.
 */
const RUN_BY_ZED: Record<string, string> = {
	compact: "Compact the conversation",
	name: "Name the session",
	model: "Pick the model",
	thinking: "Set the thinking level",
	quit: "Quit pi",
};
/** As pi 1.5.0 describes them (`BUILTIN_SLASH_COMMANDS`, which it doesn't export). */
const TYPED_FOR_ZED: Record<string, string> = {
	settings: "Open settings menu",
	tree: "Navigate session tree (switch branches)",
	"scoped-models": "Enable/disable models for Ctrl+P cycling",
	export: "Export session (HTML default, or specify path: .html/.jsonl)",
	import: "Import a JSONL session, preserving its ID and working directory",
	share: "Share session via a Radius artifact or a GitHub gist",
	bug: "Report a bug to the Pi developers",
	copy: "Copy last agent message to clipboard",
	session: "Show session info and stats",
	changelog: "Show changelog entries",
	hotkeys: "Show all keyboard shortcuts",
	fork: "Create a new fork from a previous user message",
	clone: "Duplicate the current session at the current position",
	trust: "Save project trust decision for future sessions",
	login: "Configure provider authentication",
	logout: "Remove provider authentication",
	new: "Start a new session",
	resume: "Resume another session",
	reload: "Reload keybindings, extensions, skills, prompts, themes, and context files",
};

/** One message the box left, as it writes it. */
interface InboxMessage {
	sessionId?: string;
	text?: string;
	/** Image files on this machine, sent with `text`. */
	images?: string[];
	/** One of RUN_BY_ZED or TYPED_FOR_ZED, with what follows the command. */
	command?: string;
	args?: string;
	/** Stop the current turn, as Escape does. */
	abort?: boolean;
}

/** pi's input line under the sidebar's box: drawn only while it has text. */
class LineUnderTheBox extends CustomEditor {
	render(width: number): string[] {
		return this.getText() ? super.render(width) : [];
	}
}

/** What the process keeps across the extension instances pi makes for each session. */
interface ProcessState {
	startedAt: number;
	procStart?: string;
	version?: string;
	inboxCleared: boolean;
	exitHandler: boolean;
	runningFile?: string;
}

function processState(): ProcessState {
	const key = "__zedSidebarProcess";
	const global = globalThis as unknown as Record<string, ProcessState | undefined>;
	let state = global[key];
	if (!state) {
		state = {
			startedAt: Math.round(Date.now() - process.uptime() * 1000),
			inboxCleared: false,
			exitHandler: false,
		};
		try {
			// The 22nd field: when the process started, in clock ticks since boot.
			const stat = fs.readFileSync("/proc/self/stat", "utf8");
			state.procStart = stat.slice(stat.lastIndexOf(")") + 2).split(" ")[19];
		} catch {}
		import("@earendil-works/pi-coding-agent")
			.then((pi: any) => {
				if (typeof pi.VERSION === "string") state!.version = pi.VERSION;
			})
			.catch(() => {});
		global[key] = state;
	}
	return state;
}

function removeQuietly(file: string) {
	try {
		fs.rmSync(file, { force: true });
	} catch {}
}

export default function zedSidebar(pi: ExtensionAPI) {
	const agentDir = process.env.PI_CODING_AGENT_DIR || path.join(os.homedir(), ".pi", "agent");
	const runningDir = path.join(agentDir, "zed", "running");
	const runningFile = path.join(runningDir, `${process.pid}.json`);
	const inboxDir = path.join(agentDir, "zed", "inbox", String(process.pid));
	const keep = process.env.ZED_PI_KEEP || undefined;
	const proc = processState();

	let ctx: any;
	let active = false;
	let state = "idle";
	let stateBeforeWork = "idle";
	let stateSince = Date.now();
	let detail: string | undefined;
	let outcome: string | undefined;
	let compacting = false;
	let timer: ReturnType<typeof setInterval> | undefined;
	let tmux: string | undefined;
	let tmuxSocket: string | undefined;
	/** Until a session has a name, the sidebar shows its first message. */
	let firstPrompt: string | undefined;
	/** Messages taken from the inbox, waiting for their turn, as `.taking` files. */
	const queue: string[] = [];
	let delivering = false;
	let editor: LineUnderTheBox | undefined;

	const modelName = (model: any) => (model ? `${model.provider}/${model.id}` : undefined);

	function models(): string[] {
		try {
			const scoped = (ctx?.scopedModels ?? []).map((entry: any) => modelName(entry.model));
			if (scoped.length) return scoped.filter(Boolean);
			return (ctx?.modelRegistry?.getAvailable?.() ?? []).map(modelName).filter(Boolean);
		} catch {
			return [];
		}
	}

	function commands() {
		const listed: { name: string; description: string; source: string }[] = [];
		try {
			for (const command of pi.getCommands()) {
				listed.push({ name: command.name, description: command.description ?? "", source: command.source });
			}
		} catch {}
		for (const [name, description] of Object.entries(RUN_BY_ZED)) {
			listed.push({ name, description, source: "zed" });
		}
		for (const [name, description] of Object.entries(TYPED_FOR_ZED)) {
			listed.push({ name, description, source: "zed" });
		}
		return listed;
	}

	function write() {
		if (!active || !ctx) return;
		let context: any;
		try {
			const usage = ctx.getContextUsage?.();
			if (usage) context = { tokens: usage.tokens ?? undefined, contextWindow: usage.contextWindow };
		} catch {}
		const running = {
			format: FORMAT,
			version: proc.version,
			pid: process.pid,
			procStart: proc.procStart,
			startedAt: proc.startedAt,
			keep,
			tmux,
			tmuxSocket,
			sessionId: ctx.sessionManager.getSessionId(),
			sessionFile: ctx.sessionManager.getSessionFile(),
			cwd: ctx.cwd,
			name: pi.getSessionName?.() || firstPrompt,
			state,
			detail,
			stateSince,
			model: modelName(ctx.model),
			thinking: pi.getThinkingLevel?.(),
			models: models(),
			commands: commands(),
			context,
		};
		try {
			fs.mkdirSync(runningDir, { recursive: true });
			const temp = `${runningFile}.tmp`;
			fs.writeFileSync(temp, JSON.stringify(running));
			fs.renameSync(temp, runningFile);
		} catch {}
	}

	function setState(next: string, why?: string) {
		if (state === next && detail === why) return;
		if (next === "working" && state !== "working") stateBeforeWork = state === "blocked" ? "idle" : state;
		state = next;
		detail = why;
		stateSince = Date.now();
		write();
	}

	function receipt(file: string, reason: string) {
		const base = file.replace(/\.taking$/, "");
		try {
			fs.writeFileSync(`${base}.failed`, JSON.stringify({ reason }));
		} catch {}
		removeQuietly(file);
	}

	/** Hands one taken message to pi, or answers why it can't. */
	async function deliver(file: string) {
		let message: InboxMessage;
		try {
			message = JSON.parse(fs.readFileSync(file, "utf8"));
		} catch {
			ctx?.ui?.notify?.("The sidebar left a message pi can't read.", "warning");
			receipt(file, "pi couldn't read the message");
			return;
		}
		if (message.sessionId && message.sessionId !== ctx?.sessionManager?.getSessionId()) {
			receipt(file, "the session changed");
			return;
		}
		if (message.command) {
			removeQuietly(file);
			await runCommand(message.command, message.args ?? "");
			return;
		}
		if (!ctx?.model) {
			receipt(file, "pi has no model selected");
			return;
		}
		const images = (message.images ?? []).flatMap((image) => {
			const mimeType = IMAGE_TYPES[path.extname(image).toLowerCase()];
			if (!mimeType) return [];
			try {
				return [{ type: "image" as const, data: fs.readFileSync(image).toString("base64"), mimeType }];
			} catch {
				return [];
			}
		});
		const text = message.text ?? "";
		const content = images.length ? [{ type: "text" as const, text }, ...images] : text;
		removeQuietly(file);
		// While pi works the message waits for the turn to end, as one sent in
		// Claude's box does; pi ignores this while it is idle. Commands,
		// templates and skills run as typed.
		pi.sendUserMessage(content as any, { deliverAs: "followUp", expandPromptTemplates: true });
	}

	/** Runs `/command args` as if typed into pi's input line. */
	async function typeCommand(command: string, args: string) {
		const typed = args ? `/${command} ${args}` : `/${command}`;
		if (editor?.onSubmit) {
			await editor.onSubmit(typed);
		} else {
			ctx.ui?.setEditorText?.(typed);
			ctx.ui?.notify?.(`Press Enter in pi's input line to run ${typed}.`, "info");
		}
	}

	async function runCommand(command: string, args: string) {
		try {
			switch (command) {
				case "compact":
					ctx.compact(args ? { customInstructions: args } : undefined);
					break;
				case "name":
					if (args) pi.setSessionName(args);
					else await typeCommand(command, args);
					break;
				case "model": {
					// Without a model, pi's own picker.
					if (!args) {
						await typeCommand(command, args);
						break;
					}
					const slash = args.indexOf("/");
					const model = slash > 0 ? ctx.modelRegistry.find(args.slice(0, slash), args.slice(slash + 1)) : undefined;
					if (!model || !(await pi.setModel(model))) {
						ctx.ui?.notify?.(`pi couldn't switch to ${args}.`, "warning");
					}
					break;
				}
				case "thinking":
					if (args) pi.setThinkingLevel(args as any);
					else await typeCommand(command, args);
					break;
				case "quit":
					ctx.shutdown();
					break;
				default:
					await typeCommand(command, args);
			}
		} catch (error) {
			ctx?.ui?.notify?.(`The sidebar's ${command} failed: ${error}`, "error");
		}
		write();
	}

	async function deliverQueued() {
		if (delivering) return;
		delivering = true;
		try {
			// pi turns a message down while it compacts.
			while (queue.length && active && !compacting) {
				await deliver(queue.shift()!);
			}
		} finally {
			delivering = false;
		}
	}

	function readInbox() {
		if (!active) return;
		// The time pi isn't idle is the time it works, also without an event
		// of its own, as while it compacts or summarizes the session tree.
		if (state !== "blocked") {
			const idle = ctx?.isIdle?.() ?? true;
			if (!idle && state !== "working") setState("working");
			if (idle && state === "working" && !compacting) setState("idle");
		}
		let names: string[];
		try {
			names = fs.readdirSync(inboxDir).filter((name) => name.endsWith(".json")).sort();
		} catch {
			return;
		}
		for (const name of names) {
			const file = path.join(inboxDir, name);
			const taking = `${file.slice(0, -".json".length)}.taking`;
			try {
				fs.renameSync(file, taking);
			} catch {
				// The box took it back meanwhile.
				continue;
			}
			let message: InboxMessage | undefined;
			try {
				const age = Date.now() - fs.statSync(taking).mtimeMs;
				message = JSON.parse(fs.readFileSync(taking, "utf8"));
				if (age > MESSAGE_MAX_AGE_MS) {
					receipt(taking, "the message waited too long");
					continue;
				}
			} catch {}
			if (message?.abort) {
				removeQuietly(taking);
				ctx?.abort?.();
				continue;
			}
			queue.push(taking);
		}
		void deliverQueued();
	}

	function findTmuxPane() {
		const pane = process.env.TMUX_PANE;
		const tmuxEnv = process.env.TMUX;
		if (keep || !pane || !tmuxEnv) return;
		tmuxSocket = tmuxEnv.split(",")[0];
		try {
			tmux = String(
				execFileSync("tmux", ["-S", tmuxSocket, "display-message", "-p", "-t", pane, "#{session_name}:#{window_id}.#{pane_id}"], {
					timeout: 2000,
				}),
			).trim() || undefined;
		} catch {}
	}

	pi.on("session_start", async (_event, context) => {
		if (context.mode !== "tui") return;
		ctx = context;
		active = true;
		state = "idle";
		stateBeforeWork = "idle";
		stateSince = Date.now();
		detail = undefined;
		outcome = undefined;
		firstPrompt = undefined;
		try {
			for (const entry of context.sessionManager.getEntries()) {
				const message = (entry as any).message;
				if (entry.type !== "message" || message?.role !== "user") continue;
				const content = message.content;
				const text = typeof content === "string" ? content : content?.find?.((block: any) => block.type === "text")?.text;
				if (text) {
					firstPrompt = String(text).split("\n")[0].slice(0, 200);
					break;
				}
			}
		} catch {}
		if (!proc.inboxCleared) {
			// What is there was left for an earlier process with this pid.
			proc.inboxCleared = true;
			try {
				fs.rmSync(inboxDir, { recursive: true, force: true });
			} catch {}
			findTmuxPane();
		}
		try {
			fs.mkdirSync(inboxDir, { recursive: true });
		} catch {}
		// pi puts its own input line and footer back for each session.
		if (process.env.ZED_PI_BOX === "1") {
			context.ui.setEditorComponent((tui, theme, keybindings) => {
				editor = new LineUnderTheBox(tui, theme, keybindings);
				return editor;
			});
			context.ui.setFooter(() => ({ render: () => [], invalidate() {} }));
		}
		proc.runningFile = runningFile;
		if (!proc.exitHandler) {
			proc.exitHandler = true;
			process.on("exit", () => {
				if (proc.runningFile) removeQuietly(proc.runningFile);
			});
		}
		write();
		timer = setInterval(readInbox, INBOX_POLL_MS);
		timer.unref?.();
	});

	pi.on("session_before_switch", async (event, context) => {
		if (!active || !event.targetSessionFile) return;
		// pi has no lock of its own on a session; two pis on one would both write it.
		try {
			for (const name of fs.readdirSync(runningDir)) {
				if (!name.endsWith(".json") || name === `${process.pid}.json`) continue;
				const other = JSON.parse(fs.readFileSync(path.join(runningDir, name), "utf8"));
				if (other.sessionFile !== event.targetSessionFile) continue;
				try {
					process.kill(other.pid, 0);
				} catch {
					continue;
				}
				context.ui?.notify?.("This session is open in another pi.", "warning");
				return { cancel: true };
			}
		} catch {}
	});

	pi.on("session_info_changed", async () => write());
	pi.on("model_select", async () => write());
	pi.on("thinking_level_select", async () => write());

	pi.on("before_agent_start", async (event: any) => {
		if (!active) return;
		if (!firstPrompt && event.prompt) firstPrompt = String(event.prompt).split("\n")[0].slice(0, 200);
		setState("working");
	});
	pi.on("agent_start", async () => {
		if (!active) return;
		outcome = undefined;
		setState("working");
	});
	pi.on("agent_before_settle", async (event: any) => {
		if (!active) return;
		outcome = event.outcome;
		if (outcome === "error") {
			const messages = event.context?.contextMessages ?? [];
			const last = [...messages].reverse().find((message: any) => message.role === "assistant");
			detail = String(last?.errorMessage ?? "pi stopped with an error").split("\n")[0];
		}
	});
	pi.on("agent_settled", async (event) => {
		if (!active) return;
		if (event.aborted) setState("idle");
		else if (outcome === "error") setState("error", detail);
		else setState("done");
		outcome = undefined;
	});
	pi.on("session_before_compact", async () => {
		if (!active) return;
		compacting = true;
		setState("working");
	});
	const compacted = async () => {
		if (!active) return;
		compacting = false;
		// pi clears its compaction a moment after this event.
		setTimeout(() => {
			if (!compacting && ctx?.isIdle?.() && state === "working") setState(stateBeforeWork);
			void deliverQueued();
		}, 50);
	};
	pi.on("session_compact", compacted);
	pi.on("session_compact_failed", compacted);
	pi.on("ui_prompt_start", async (event) => {
		if (!active) return;
		stateBeforeWork = state === "blocked" ? stateBeforeWork : state;
		setState("blocked", event.title);
	});
	pi.on("ui_prompt_end", async () => {
		if (!active) return;
		setState(ctx?.isIdle?.() ? (stateBeforeWork === "working" ? "idle" : stateBeforeWork) : "working");
	});

	pi.on("session_shutdown", async (event) => {
		if (!active) return;
		active = false;
		if (timer) clearInterval(timer);
		timer = undefined;
		// A new instance takes over for the next session; what this one took
		// from the inbox for this session goes back with a reason.
		for (const file of queue.splice(0)) receipt(file, "the session changed");
		if (event.reason === "quit") {
			removeQuietly(runningFile);
			proc.runningFile = undefined;
		}
	});
}
