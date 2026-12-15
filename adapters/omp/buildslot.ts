// Optional adapter for OMP. The CLI and service work independently of this file.
import type { ExtensionAPI, ExtensionContext } from '@oh-my-pi/pi-coding-agent';
import { execFile } from 'node:child_process';
import { readFileSync, statSync } from 'node:fs';
import { createConnection } from 'node:net';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';

const run = promisify(execFile);
const home = process.env.BUILDSLOT_HOME ?? join(homedir(), '.buildslot');
const file = join(home, 'run/state.json');
const binary = process.env.BUILDSLOT_BIN ?? join(homedir(), '.local/bin/buildslot');
const quote = (text: string) => `'${text.replaceAll("'", "'\\''")}'`;
const wrapped = /^buildslot\s+run\s+/;
const build = /^(?:cargo (?:test|build|check|clippy|run)|go (?:test|build|vet|install)|(?:bun|npm|pnpm|yarn) (?:run )?(?:build|test|install|ci|lint|typecheck)|(?:docker|podman) build|make|cmake|ninja|xcodebuild|cc|gcc|clang\+\+|clang|tsc|vitest)(?:[\s:]|$)/;

type Ticket = {
    director: number; actor: string; session: string; call: string;
    phase: 'queued' | 'granted' | 'running'; position: number;
    waiting_for: string; waited_seconds: number; mib: number;
};
type State = { jobs: Record<string, Ticket>; alert?: string; history: { disk_low: boolean } };
type Subscription = {
    id: string; wake: (message: string) => void; progress?: (message: string) => Promise<void>;
    summary: string; updated: number; signature: string;
};

function notify(message: object): Promise<void> {
    return new Promise((resolve, reject) => {
        const socket = createConnection(join(home, 'run/queue.sock'));
        let reply = '';
        socket.setEncoding('utf8');
        socket.setTimeout(5000, () => socket.destroy(new Error('Buildslot did not respond')));
        socket.once('connect', () => socket.write(JSON.stringify(message) + '\n'));
        socket.on('data', (chunk: string) => { reply += chunk; });
        socket.once('error', reject);
        socket.once('end', () => {
            if (reply.trim() === '"Ack"') resolve();
            else reject(new Error('Buildslot did not acknowledge the request'));
        });
    });
}

function position(key: string, job: Ticket) {
    return `Pending ${key} | position ${job.position} | ${job.position - 1} ahead | ${job.waiting_for} | ${job.waited_seconds}s`;
}

export default function buildslot(pi: ExtensionAPI) {
    const waiting = new Map<string, Subscription>();
    pi.registerCommand('buildslot', {
        description: 'Buildslot status | config [path | set KEY=VALUE ... | reset] | on | off | cancel TICKET',
        handler: async (line: string, ctx: ExtensionContext) => {
            const args = line.trim() ? line.trim().split(/\s+/) : ['status'];
            if (!['status','cancel','on','off','config'].includes(args[0])) {
                ctx.ui.notify('Use /buildslot status, config, on, off or cancel', 'warning');
                return;
            }
            try {
                const { stdout } = await run(binary, args, {timeout: 8000,
                    env: {...process.env, BUILDSLOT_OWNER: ctx.sessionManager.getSessionId()}});
                ctx.ui.notify(stdout.trim(), 'info');
            } catch (error) { ctx.ui.notify(String(error), 'error'); }
        },
    });

    pi.on('tool_call', (event, ctx) => {
        if (event.toolName !== 'bash' || typeof event.input.command !== 'string') return;
        const command = event.input.command.trim();
        const owner = `BUILDSLOT_OWNER=${quote(ctx.sessionManager.getSessionId())}`;
        if (/^buildslot cancel [0-9a-f]{32}$/.test(command)) {
            return {input: {...event.input, command: `${owner} ${quote(binary)} ${command.slice(10)}`}};
        }
        if (ctx.agent.kind === 'sub' && /^buildslot\s+(?:on|off|config\s+(?:set|reset))\b/.test(command)) {
            return {block:true, reason:'Global policy changes are reserved for the operator.'};
        }
        const prefix = command.match(/^cd\s+[^;&|\n<>`$()]+\s*&&\s*/)?.[0] ?? '';
        const action = command.slice(prefix.length);
        const explicit = wrapped.exec(action);
        if (!explicit && !build.test(action)) return;
        // Never repeat an arbitrary shell prefix, redirect or command substitution on wake.
        if (event.input.name || /[<>;\n&|`]|\$\(|[()]/.test(action)) {
            return {block:true, reason:'Run one foreground build without shell operators. Put complex builds in a script and use buildslot run -- ./script.'};
        }
        const control = `--client-pid ${process.pid} --agent ${quote(ctx.agent.id)} --call-id ${quote(event.toolCallId)}`;
        const rest = explicit ? action.slice(explicit[0].length) : `-- ${action}`;
        return {input:{...event.input,command:`${prefix}${owner} ${quote(binary)} run ${control} ${rest}`}};
    });

    pi.on('tool_result', (event, ctx) => {
        if (event.toolName === 'wait' && waiting.size) {
            const text = Array.from(waiting.values(), w => w.summary).join('\n');
            return {content:[...(event.content ?? []),{type:'text',text}],additionalContext:'Wait for Wake before resuming.'};
        }
        if (event.toolName !== 'bash' || !String(event.input.command).includes(`--client-pid ${process.pid} --agent `)
            || (event.details as {exitCode?:number} | undefined)?.exitCode !== 75) return;
        const session = ctx.sessionManager.getSessionId();
        const state: State = JSON.parse(readFileSync(file,'utf8'));
        const entry = Object.entries(state.jobs).find(([,job]) => job.session === session && job.actor === ctx.agent.id
            && job.call === event.toolCallId && job.director === process.pid && job.phase !== 'running');
        if (!entry) return; // Preserve genuine build exit code 75.
        const [key,job] = entry;
        let sub = waiting.get(key);
        if (!sub) {
            if (!ctx.startAsyncJob) return {additionalContext:'This OMP version lacks background subscriptions. Inspect buildslot status before continuing.'};
            const result = Promise.withResolvers<string>();
            const watch: Subscription = {id:'',wake:result.resolve,updated:Date.now(),signature:'',
                summary:job.phase === 'queued' ? position(key,job) : `Pending ${key} | waking`};
            watch.id = ctx.startAsyncJob(`Buildslot ${key.slice(0,8)}`, async ({signal,reportProgress}) => {
                watch.progress = reportProgress;
                const abort = () => result.reject(signal.reason);
                try {
                    if (signal.aborted) abort();
                    else signal.addEventListener('abort', abort, {once:true});
                    return await result.promise;
                } finally {
                    signal.removeEventListener('abort',abort);
                    waiting.delete(key);
                    if (signal.aborted) await notify({op:'cancel',key,owner:{director:process.pid,actor:ctx.agent.id,session}});
                }
            }, {intent:'Wait for build capacity'});
            waiting.set(key,watch);
            sub = watch;
        }
        const text = `${sub.summary}. Use wait for ${sub.id}. After Wake run the identical command in this directory to consume this ticket. No build has started.`;
        return {content:[{type:'text',text}],isError:false,details:{state:'Pending',ticket:key,jobId:sub.id}};
    });

    let stop: (()=>void) | undefined;
    function start(ctx: ExtensionContext) {
        stop?.();
        let heartbeat = 0, active = true, busy = false, reported = false, seen = '', stamp = -1;
        let state: State | undefined;
        const owner = {director:process.pid,actor:ctx.agent.id,session:ctx.sessionManager.getSessionId()};
        const timer = ctx.setInterval(async () => {
            if (busy || !active) return;
            busy = true;
            try {
                const mtime = statSync(file,{throwIfNoEntry:false})?.mtimeMs ?? 0;
                if (mtime !== stamp) {
                    state = mtime ? JSON.parse(readFileSync(file,'utf8')) : undefined;
                    stamp = mtime;
                }
                const now = Date.now();
                for (const [key,sub] of waiting) {
                    const job = state?.jobs[key];
                    if (!job) sub.wake(`Ticket ${key} cancelled or expired. Verify the original job. Do not claim success.`);
                    else if (job.phase === 'granted') sub.wake(`Wake ${key} | immediately run the identical original command in its original directory to consume this ticket.`);
                    else if (job.phase === 'running') sub.wake(`Running ${key} | wait for the original build.`);
                    else {
                        const signature = `${job.position}/${job.waiting_for}`;
                        sub.summary = position(key,job);
                        if (signature !== sub.signature || now-sub.updated >= 60000) {
                            sub.updated = now;
                            sub.signature = signature;
                            await sub.progress?.(sub.summary);
                        }
                    }
                }
                if (waiting.size && now >= heartbeat) {
                    await notify({op:'beat',owner});
                    heartbeat=now+10000;
                }
                if (state?.alert && state.alert !== seen && state.history.disk_low) {
                    await pi.sendMessage({customType:'buildslot.disk',display:true,
                        content:'Low disk space. Release only your own unused, disposable outputs. Preserve worktrees, caches and evidence. Wait for the original ticket.'},{deliverAs:'steer'});
                    seen = state.alert;
                }
                reported=false;
            } catch(error) {
                if (!reported && active) {
                    reported=true;
                    await pi.sendMessage({customType:'buildslot.error',display:true,content:`Check the original Buildslot ticket before resubmitting. ${String(error).slice(0,200)}`});
                }
            } finally { busy=false; }
        },1500);
        stop=()=>{ active=false; ctx.clearTimer(timer); };
    }
    pi.on('session_start', (_,ctx)=>start(ctx));
    pi.on('session_switch', (_,ctx)=>start(ctx));
    pi.on('session_shutdown', ()=>stop?.());
}
