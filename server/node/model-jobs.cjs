'use strict';

// Model jobs: durable server-side relay for model-preset LLM requests.
// The server is a RECORDER — it makes the upstream HTTP request, streams the
// response bytes to the client unchanged, and appends the same bytes to an
// append-only on-disk journal. It never parses SSE/JSON response content;
// interpretation always happens in the client's existing parsers. A client
// that disconnects mid-generation can later replay the journal from byte 0
// (+ live tail while the job is still running) to recover the response.
// See .agent/notes/model-preset-server-side-requests.md (v2 design).

const Database = require('better-sqlite3');
const path = require('path');
const { once } = require('events');
const { finished } = require('node:stream/promises');
const fs = require('fs');
const fsp = require('fs/promises');
const http = require('http');
const https = require('https');
const nodeCrypto = require('crypto');
const { setTimeout: sleep } = require('timers/promises');
const { normalizeForwardHeaders } = require('./utils.cjs');

const MODEL_JOB_DEFAULT_TIMEOUT_MS = 600000;
const MODEL_JOB_MAX_TIMEOUT_MS = 3600000;
const MODEL_JOB_MAX_JOURNAL_BYTES = 256 * 1024 * 1024;
// Fallback wake-up for tail readers; normally the per-job notify list wakes
// them immediately after each journal write, so this only guards edge races.
const MODEL_JOB_TAIL_FALLBACK_MS = 1000;
const MODEL_JOB_CLEANUP_INTERVAL_MS = 10 * 60 * 1000;
const MODEL_JOB_MAX_RETAINED_TERMINAL = 50;
const MODEL_JOB_MAX_RETAINED_AGE_MS = 7 * 24 * 60 * 60 * 1000;

const TERMINAL_STATUSES = ['done', 'failed', 'aborted'];

function normalizeTimeoutMs(timeoutMs) {
    if (!Number.isFinite(timeoutMs) || timeoutMs <= 0) {
        return MODEL_JOB_DEFAULT_TIMEOUT_MS;
    }
    return Math.min(MODEL_JOB_MAX_TIMEOUT_MS, Math.max(1, Math.floor(timeoutMs)));
}

// Shared strip-list from utils.cjs normalizeForwardHeaders (risu-auth and
// hop-by-hop headers), plus two model-job extras: keys are lowercased BEFORE
// stripping (so e.g. `Risu-Auth` cannot slip past the lowercase strip-set),
// and `accept-encoding: identity` is forced so upstream sends plain bytes —
// the journal must be replayable without a decompression step, and the
// recorder never transforms what it records.
function normalizeUpstreamHeaders(input) {
    if (!input || typeof input !== 'object' || Array.isArray(input)) {
        input = {};
    }
    const lowered = {};
    for (const [key, value] of Object.entries(input)) {
        if (typeof key !== 'string') continue;
        if (typeof value === 'string') {
            lowered[key.toLowerCase()] = value;
        }
    }
    const normalized = normalizeForwardHeaders(lowered);
    normalized['accept-encoding'] = 'identity';
    return normalized;
}

// Native http/https request with abort support — mirrors the approach of
// requestLocalTargetStream in server.cjs (native client so the body arrives
// as raw bytes, no implicit decompression like Node's fetch).
function requestUpstreamStream(targetUrl, arg) {
    return new Promise((resolve, reject) => {
        const parsedUrl = new URL(targetUrl);
        const client = parsedUrl.protocol === 'https:' ? https : http;
        const headers = { ...arg.headers };
        if (!headers['host']) {
            headers['host'] = parsedUrl.host;
        }
        if (arg.bodyBuffer) {
            headers['content-length'] = String(arg.bodyBuffer.length);
        }

        let settled = false;
        let upstreamRes = null;
        const finishReject = (error) => {
            if (settled) return;
            settled = true;
            reject(error);
        };

        const req = client.request(parsedUrl, {
            method: arg.method,
            headers
        }, (res) => {
            if (settled) {
                res.destroy();
                return;
            }
            settled = true;
            upstreamRes = res;
            resolve({
                status: res.statusCode || 502,
                headers: res.headers,
                body: res
            });
        });

        // Native Node.js HTTP agents may enable TCP keepalive with a very
        // short probe interval (1s / 10 retries). If an intermediary stops
        // answering probes while a model is thinking, Linux can terminate the
        // connection with read ETIMEDOUT well before the request timeout.
        // Keep this upstream model-job socket alive via the request timeout
        // instead of aggressive TCP keepalive probes.
        req.on('socket', (socket) => {
            socket.setKeepAlive(false);
        });

        req.on('error', (error) => {
            finishReject(error);
        });

        req.setTimeout(arg.timeoutMs, () => {
            req.destroy(new Error(`Upstream request timed out after ${arg.timeoutMs}ms`));
        });

        if (arg.signal) {
            // Stays registered for the whole request lifetime (not removed at
            // header time) so an abort also tears down a mid-stream body. The
            // signal's own lifetime is the job's, so no listener leak.
            const onAbort = () => {
                const abortError = new Error('Model job aborted');
                abortError.name = 'AbortError';
                if (upstreamRes) upstreamRes.destroy(abortError);
                req.destroy(abortError);
            };
            if (arg.signal.aborted) {
                onAbort();
                return;
            }
            arg.signal.addEventListener('abort', onAbort, { once: true });
        }

        if (arg.bodyBuffer) {
            req.write(arg.bodyBuffer);
        }
        req.end();
    });
}

// Factory bound to a save directory. server.cjs wires the real save/ path;
// tests wire a temp dir. Metadata lives in its own SQLite file
// (save/model-jobs.db) rather than logs.db — the logs module opens its DB at
// module load against process.cwd(), and job metadata has a different
// lifecycle (rotation by job, not by row count), so a dedicated file keeps
// the two domains independent and testable.
function createModelJobs(opts = {}) {
    const saveDir = opts.saveDir || path.join(process.cwd(), 'save');
    const journalDir = path.join(saveDir, 'model-jobs');
    fs.mkdirSync(journalDir, { recursive: true });

    const db = new Database(path.join(saveDir, 'model-jobs.db'));
    db.pragma('journal_mode = WAL');
    db.pragma('synchronous = NORMAL');
    db.pragma('busy_timeout = 5000');

    // SECURITY: no target URL, no request headers, no request body in this
    // schema — auth material lives only in memory for the lifetime of the
    // upstream request. Only non-sensitive job metadata is persisted.
    //
    // `kind`: 'main' = a chat generation. Its journal decodes to a chat message,
    // so it participates in boot recovery and the per-chat single-job guard.
    // 'aux' = a pipeline side request (translate / memory summarization / …)
    // riding the job transport ONLY for its reconnectable stream: relay-only,
    // excluded from recovery lists (its journal is NOT a chat message) and from
    // the per-chat guard (aux runs sequentially within a send anyway).
    db.exec(`
        CREATE TABLE IF NOT EXISTS model_jobs (
            id TEXT PRIMARY KEY,
            chat_id TEXT NOT NULL,
            generation_id TEXT,
            adapter_kind TEXT,
            model TEXT,
            model_label TEXT,
            target_origin TEXT,
            kind TEXT NOT NULL DEFAULT 'main',
            streaming INTEGER NOT NULL DEFAULT 0,
            input_tokens INTEGER,
            output_tokens INTEGER,
            max_context INTEGER,
            status TEXT NOT NULL,
            upstream_status INTEGER,
            content_type TEXT,
            error TEXT,
            created_at INTEGER NOT NULL,
            ended_at INTEGER,
            bytes INTEGER NOT NULL DEFAULT 0,
            claimed INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_model_jobs_chat ON model_jobs(chat_id, status);
    `);
    const columns = new Set(db.pragma('table_info(model_jobs)').map((column) => column.name));
    for (const [name, definition] of [
        ['kind', "TEXT NOT NULL DEFAULT 'main'"], ['model', 'TEXT'], ['target_origin', 'TEXT'],
        ['model_label', 'TEXT'], ['input_tokens', 'INTEGER'], ['output_tokens', 'INTEGER'],
        ['max_context', 'INTEGER'], ['char_id', 'TEXT']
    ]) {
        if (!columns.has(name)) db.exec(`ALTER TABLE model_jobs ADD COLUMN ${name} ${definition}`);
    }

    // Resumable sends: one tombstone per (chat_id, char_id) marking "a send was
    // started here and has not concluded". Holds NO pipeline state — the send's
    // durable ingredients live elsewhere (user message in chat data, hypa partials
    // in hypaV3Data, the main response in the job journal). A returning client
    // lists these, applies its idempotency checks, and re-runs the send when
    // the response truly never made it. See the design note §C.
    const psInfo = db.prepare('PRAGMA table_info(pending_sends)').all();
    if (psInfo.length === 0) {
        db.exec(`
            CREATE TABLE pending_sends (
                chat_id TEXT NOT NULL,
                char_id TEXT NOT NULL DEFAULT '',
                generation_id TEXT,
                user_message_id TEXT,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (chat_id, char_id)
            );
        `);
    } else {
        const charCol = psInfo.find((c) => c.name === 'char_id');
        const hasMsgCol = psInfo.some((c) => c.name === 'user_message_id');
        if (!charCol || Number(charCol.pk) === 0 || Number(charCol.notnull) === 0 || !hasMsgCol) {
            const charExpr = charCol ? "COALESCE(char_id, '')" : "''";
            const msgExpr = hasMsgCol ? 'user_message_id' : 'NULL';
            db.transaction(() => {
                db.exec(`
                    CREATE TABLE pending_sends_v2 (
                        chat_id TEXT NOT NULL,
                        char_id TEXT NOT NULL DEFAULT '',
                        generation_id TEXT,
                        user_message_id TEXT,
                        created_at INTEGER NOT NULL,
                        PRIMARY KEY (chat_id, char_id)
                    );
                    INSERT OR REPLACE INTO pending_sends_v2 (chat_id, char_id, generation_id, user_message_id, created_at)
                    SELECT chat_id, ${charExpr}, generation_id, ${msgExpr}, created_at FROM pending_sends;
                    DROP TABLE pending_sends;
                    ALTER TABLE pending_sends_v2 RENAME TO pending_sends;
                `);
            })();
        }
    }

    const stmtInsert = db.prepare(`
        INSERT INTO model_jobs (id, chat_id, char_id, generation_id, adapter_kind, model, model_label, target_origin, kind, streaming, input_tokens, output_tokens, max_context, status, created_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'running', ?)
    `);
    const stmtGet = db.prepare(`SELECT * FROM model_jobs WHERE id = ?`);
    const stmtByGen = db.prepare(`SELECT * FROM model_jobs WHERE generation_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1`);
    const stmtByGenChat = db.prepare(`SELECT * FROM model_jobs WHERE generation_id = ? AND chat_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1`);
    const stmtRunningByGenChat = db.prepare(`SELECT id, bytes FROM model_jobs WHERE status = 'running' AND generation_id = ? AND chat_id = ?`);
    const stmtRunningByGenChatChar = db.prepare(`SELECT id, bytes FROM model_jobs WHERE status = 'running' AND generation_id = ? AND chat_id = ? AND char_id = ?`);
    const stmtRunningForOwner = db.prepare(`SELECT id, generation_id, chat_id FROM model_jobs WHERE (chat_id = ? OR char_id = ?) AND status = 'running' AND kind = 'main' LIMIT 1`);
    const stmtSetUpstream = db.prepare(`UPDATE model_jobs SET upstream_status = ?, content_type = ? WHERE id = ? AND status = 'running'`);
    const stmtFinalize = db.prepare(`UPDATE model_jobs SET status = ?, error = ?, ended_at = ?, bytes = ? WHERE id = ? AND status = 'running'`);
    const stmtCancel = db.prepare("UPDATE model_jobs SET status = 'aborted', ended_at = ?, bytes = ? WHERE id = ? AND status = 'running'");
    const stmtClaim = db.prepare(`UPDATE model_jobs SET claimed = 1 WHERE id = ?`);
    const stmtDelete = db.prepare(`DELETE FROM model_jobs WHERE id = ?`);
    // Recovery views are MAIN-only: an aux journal is not a chat message, so
    // recovering it would insert garbage into a chat (the failure mode the
    // Gemini-cache fetch split fixed — see the design note §8-2).
    const stmtListActive = db.prepare(`SELECT * FROM model_jobs WHERE status = 'running' AND kind = 'main' ORDER BY created_at DESC`);
    // Oldest first: recovery appends each job's message to the chat in the order
    // returned, so newest-first would insert a later reply above an earlier one
    // when more than one unclaimed job piled up for the same chat.
    const stmtListUnclaimed = db.prepare(`
        SELECT * FROM model_jobs WHERE status IN ('done', 'failed') AND claimed = 0 AND kind = 'main' ORDER BY created_at ASC
    `);
    const stmtSnapshot = db.prepare(`
        SELECT * FROM model_jobs WHERE kind = 'main'
        AND (status = 'running' OR (status IN ('done', 'failed') AND claimed = 0))
        ORDER BY created_at ASC, rowid ASC
    `);
    const stmtMarkRunningFailed = db.prepare(`
        UPDATE model_jobs SET status = 'failed', error = ?, ended_at = ? WHERE status = 'running'
    `);
    // Rotation candidates: terminal jobs beyond the retention cap. Keep order
    // is unclaimed-MAIN-first then newest, so OFFSET skips the keepers and
    // returns the eviction set — aux jobs, claimed jobs and the oldest go
    // first. (An unclaimed aux job — client died mid-request — is worthless:
    // nothing ever recovers it, so it must not crowd out unrecovered mains.)
    // An aborted job is never recovered either (the client recovers 'done'
    // and reports 'failed'; the user stopped it), so it gets no priority.
    const stmtTerminalOverflow = db.prepare(`
        SELECT id FROM model_jobs WHERE status IN ('done', 'failed', 'aborted')
        ORDER BY (CASE WHEN claimed = 0 AND kind = 'main' AND status != 'aborted' THEN 0 ELSE 1 END) ASC, ended_at DESC
        LIMIT -1 OFFSET ?
    `);
    // Age expiry only spares unclaimed MAIN rows — a response no client has
    // recovered yet (e.g. offline for a week) is kept until the overflow cap
    // evicts it. Claimed rows, aux jobs and aborted jobs expire by age.
    const stmtTerminalExpired = db.prepare(`
        SELECT id FROM model_jobs WHERE status IN ('done', 'failed', 'aborted') AND (claimed = 1 OR kind = 'aux' OR status = 'aborted') AND ended_at < ?
    `);
    const stmtPendingUpsert = db.prepare(`
        INSERT INTO pending_sends (chat_id, char_id, generation_id, user_message_id, created_at) VALUES (?, ?, ?, ?, ?)
        ON CONFLICT(chat_id, char_id) DO UPDATE SET generation_id = excluded.generation_id, user_message_id = excluded.user_message_id, created_at = excluded.created_at
    `);
    const stmtPendingDelete = db.prepare(`
        DELETE FROM pending_sends
        WHERE chat_id = ?
          AND (
              ? IS NULL
              OR (? = '' AND (generation_id IS NULL OR generation_id = ''))
              OR (? <> '' AND generation_id = ?)
          )
          AND (? IS NULL OR char_id = ?)
          AND (
              ? IS NULL
              OR (? = '' AND (user_message_id IS NULL OR user_message_id = ''))
              OR (? <> '' AND user_message_id = ?)
          )
          AND (? IS NULL OR created_at = ?)
    `);
    const stmtPendingList = db.prepare(`
        SELECT chat_id, generation_id, char_id, user_message_id, created_at
        FROM pending_sends
        WHERE (? IS NULL OR chat_id = ?)
          AND (? IS NULL OR char_id = ?)
          AND (? IS NULL OR generation_id = ?)
          AND (? IS NULL OR user_message_id = ?)
        ORDER BY created_at ASC
    `);
    // A pending send this old is noise (the one-shot resume window has long
    // passed); swept by the same out-of-band cleanup timer as terminal jobs.
    const stmtPendingExpired = db.prepare(`DELETE FROM pending_sends WHERE created_at < ?`);
    const PENDING_SEND_MAX_AGE_MS = 48 * 60 * 60 * 1000;

    // In-memory state for running jobs: abort controller + live byte counter
    // (the DB `bytes` column is only finalized at job end) + a notify list of
    // waiting tail readers. Keyed by job id.
    const activeJobs = new Map();

    // Bounded tombstones for out-of-order generation cancellation: if Stop lands
    // before createJob writes to SQLite, admission rejects the late creation.
    const cancelledGenerations = new Map();
    const CANCELLED_GENERATION_TTL_MS = 5 * 60 * 1000;
    const CANCELLED_GENERATION_CAP = 512;

    function pruneExpiredCancelledGenerations(now = Date.now()) {
        for (const [key, entry] of cancelledGenerations) {
            if (now - entry.at >= CANCELLED_GENERATION_TTL_MS) cancelledGenerations.delete(key);
        }
    }

    function evictOldestCancelledGenerations() {
        while (cancelledGenerations.size >= CANCELLED_GENERATION_CAP) {
            const oldestKey = cancelledGenerations.keys().next().value;
            if (oldestKey === undefined) break;
            cancelledGenerations.delete(oldestKey);
        }
    }

    function cancelledGenerationKey(generationId, chatId) {
        return `${generationId}\0${chatId}`;
    }

    function recordCancelledGeneration(generationId, chatId, ownerCharId) {
        const now = Date.now();
        pruneExpiredCancelledGenerations(now);
        const key = cancelledGenerationKey(generationId, chatId);
        // Refresh insertion order for FIFO eviction without dropping live entries on update.
        cancelledGenerations.delete(key);
        evictOldestCancelledGenerations();
        cancelledGenerations.set(key, { ownerCharId: ownerCharId || null, at: now });
    }

    function isGenerationCancelled(generationId, chatId, ownerCharId) {
        pruneExpiredCancelledGenerations();
        const entry = cancelledGenerations.get(cancelledGenerationKey(generationId, chatId));
        if (!entry) return false;
        return entry.ownerCharId === null || entry.ownerCharId === (ownerCharId || null);
    }

    // Wake every tail reader waiting on this job (new journal bytes, or the
    // job went terminal). Same-process signaling — no polling on the hot path.
    function notifyJobWaiters(job) {
        const waiters = job.waiters;
        job.waiters = [];
        for (const wake of waiters) wake();
    }

    // Resolves when the job emits (write/terminal) or after a fallback timeout.
    // If the job is already gone (terminal), resolves immediately.
    function waitForJobEvent(jobId, timeoutMs = MODEL_JOB_TAIL_FALLBACK_MS) {
        const job = activeJobs.get(jobId);
        if (!job) return Promise.resolve();
        return new Promise((resolve) => {
            const wake = () => {
                clearTimeout(timer);
                resolve();
            };
            const timer = setTimeout(() => {
                const idx = job.waiters.indexOf(wake);
                if (idx !== -1) job.waiters.splice(idx, 1);
                resolve();
            }, timeoutMs);
            job.waiters.push(wake);
            // The job may have gone terminal between the get() above and the
            // push — its final notify would have missed us, so re-check.
            if (!activeJobs.has(jobId)) notifyJobWaiters(job);
        });
    }

    function journalPath(jobId) {
        return path.join(journalDir, `${jobId}.journal`);
    }

    function rowToJson(row, active) {
        if (active?.finalizeError) throw active.finalizeError;
        return {
            id: row.id,
            chatId: row.chat_id,
            ownerCharId: row.char_id ?? undefined,
            generationId: row.generation_id,
            adapterKind: row.adapter_kind,
            model: row.model ?? undefined,
            modelLabel: row.model_label ?? undefined,
            targetOrigin: row.target_origin ?? undefined,
            kind: row.kind,
            streaming: !!row.streaming,
            status: row.status,
            upstreamStatus: row.upstream_status,
            contentType: row.content_type,
            error: row.error ?? undefined,
            createdAt: row.created_at,
            endedAt: row.ended_at ?? undefined,
            bytes: active ? active.bytesWritten : row.bytes,
            inputTokens: row.input_tokens ?? undefined,
            outputTokens: row.output_tokens ?? undefined,
            maxContext: row.max_context ?? undefined,
            claimed: !!row.claimed
        };
    }

    function getJob(jobId) {
        const row = stmtGet.get(jobId);
        if (!row) return null;
        return rowToJson(row, activeJobs.get(jobId));
    }

    // Only the two recovery views exist — there is no list-all (no client needs
    // it, and it would enumerate every retained job).
    function listJobs(filter) {
        if (filter !== 'active' && filter !== 'unclaimed') {
            return null;
        }
        const rows = filter === 'active' ? stmtListActive.all() : stmtListUnclaimed.all();
        return rows.map((row) => rowToJson(row, activeJobs.get(row.id)));
    }

    function findJobsByGeneration(generationId, chatId) {
        const row = chatId
            ? stmtByGenChat.get(generationId, chatId)
            : stmtByGen.get(generationId);
        return row ? [rowToJson(row, activeJobs.get(row.id))] : [];
    }

    function snapshotJobs() {
        const active = [];
        const unclaimed = [];
        for (const row of stmtSnapshot.all()) {
            const jobs = row.status === 'running' ? active : unclaimed;
            jobs.push(rowToJson(row, activeJobs.get(row.id)));
        }
        return { active: active.reverse(), unclaimed };
    }

    function deleteJobFiles(jobId) {
        try { fs.unlinkSync(journalPath(jobId)); } catch { /* already gone */ }
    }

    function cleanupTerminalJobs() {
        const expired = stmtTerminalExpired.all(Date.now() - MODEL_JOB_MAX_RETAINED_AGE_MS);
        const overflow = stmtTerminalOverflow.all(MODEL_JOB_MAX_RETAINED_TERMINAL);
        const ids = new Set([...expired, ...overflow].map((r) => r.id));
        for (const id of ids) {
            stmtDelete.run(id);
            deleteJobFiles(id);
        }
        stmtPendingExpired.run(Date.now() - PENDING_SEND_MAX_AGE_MS);
    }

    // --- pending sends ------------------------------------------------------

    function registerPendingSend(arg) {
        const chatId = typeof arg?.chatId === 'string' ? arg.chatId : '';
        if (!chatId) return { error: 'chatId is required', httpStatus: 400 };
        const ownerCharId = typeof arg.ownerCharId === 'string' && arg.ownerCharId ? arg.ownerCharId : '';
        const userMessageId = typeof arg.userMessageId === 'string' && arg.userMessageId ? arg.userMessageId : null;
        stmtPendingUpsert.run(
            chatId,
            ownerCharId,
            typeof arg.generationId === 'string' ? arg.generationId : null,
            userMessageId,
            Date.now()
        );
        return { success: true };
    }

    function parseOptionalCreatedAt(value) {
        if (value === undefined || value === null) return null;
        if (typeof value === 'number') {
            return Number.isSafeInteger(value) && value >= 0 ? value : NaN;
        }
        if (typeof value === 'string' && /^\d+$/.test(value)) {
            const parsed = Number(value);
            return Number.isSafeInteger(parsed) && parsed >= 0 ? parsed : NaN;
        }
        return NaN;
    }

    function runPendingDelete(chatId, generationId = null, ownerCharId = null, userMessageId = null, createdAt = null) {
        const gen = typeof generationId === 'string' ? generationId : null;
        const owner = typeof ownerCharId === 'string' ? ownerCharId : null;
        const msgId = typeof userMessageId === 'string' ? userMessageId : null;
        const ts = typeof createdAt === 'number' && Number.isSafeInteger(createdAt) ? createdAt : null;
        return stmtPendingDelete.run(
            chatId,
            gen, gen, gen, gen,
            owner, owner,
            msgId, msgId, msgId, msgId,
            ts, ts
        );
    }

    function clearPendingSend(chatId, generationId = null, ownerCharId = null, userMessageId = null, createdAt = null) {
        runPendingDelete(chatId, generationId, ownerCharId, userMessageId, createdAt);
        return { success: true };
    }

    // Atomic take: delete-and-report in one statement, so among concurrent
    // claimers exactly one sees claimed=true — the cross-device at-most-once
    // guarantee for resuming an interrupted send.
    function claimPendingSend(chatId, generationId = null, ownerCharId = null, userMessageId = null, createdAt = null) {
        const info = runPendingDelete(chatId, generationId, ownerCharId, userMessageId, createdAt);
        return { claimed: info.changes > 0 };
    }

    function listPendingSends(filters = {}) {
        const chatId = typeof filters?.chatId === 'string' && filters.chatId ? filters.chatId : null;
        const ownerCharId = typeof filters?.ownerCharId === 'string' ? filters.ownerCharId : null;
        const generationId = typeof filters?.generationId === 'string' && filters.generationId ? filters.generationId : null;
        const userMessageId = typeof filters?.userMessageId === 'string' && filters.userMessageId ? filters.userMessageId : null;
        return stmtPendingList.all(chatId, chatId, ownerCharId, ownerCharId, generationId, generationId, userMessageId, userMessageId).map((row) => ({
            chatId: row.chat_id,
            generationId: row.generation_id,
            ownerCharId: row.char_id ? row.char_id : null,
            userMessageId: row.user_message_id ?? null,
            createdAt: row.created_at,
        }));
    }

    // Server restart: upstream connections cannot be resumed, so any job that
    // was 'running' when the process died is failed on boot. (Auth headers
    // were memory-only by design, so a restart also loses them — correct.)
    function markRunningJobsFailed(reason = 'server restart') {
        stmtMarkRunningFailed.run(reason, Date.now());
    }

    // Upstream consume loop. Journal writes go through a buffered write stream
    // so upstream reads are not serialized on disk latency; `bytesWritten`
    // counts bytes handed to the stream (readers read the FILE and stop at its
    // real EOF, so the counter is display-only). A successful terminal status
    // requires the write stream to flush and close — readers that observe
    // a terminal status at EOF know the file is complete (they still do one
    // more read pass, see stream()).
    async function runJob(job, arg) {
        const ws = fs.createWriteStream(journalPath(job.id), { fd: job.fd });
        const stopUpstreamOnWriteError = new AbortController();
        let consumingUpstream = true;
        let writeError = null;
        const journalFinished = finished(ws, { cleanup: true }).catch(err => {
            writeError = err;
            if (consumingUpstream) stopUpstreamOnWriteError.abort();
        });
        let error = null;
        try {
            const upstream = await requestUpstreamStream(arg.targetUrl, {
                method: arg.method,
                headers: arg.headers,
                bodyBuffer: arg.bodyBuffer,
                timeoutMs: arg.timeoutMs,
                signal: AbortSignal.any([job.controller.signal, stopUpstreamOnWriteError.signal])
            });
            const contentType = upstream.headers['content-type'] || null;
            stmtSetUpstream.run(upstream.status, contentType, job.id);
            notifyJobWaiters(job);
            for await (const chunk of upstream.body) {
                if (job.controller.signal.aborted) break;
                if (!chunk || chunk.length === 0) continue;
                if (writeError) throw writeError;
                if (job.bytesWritten + chunk.length > MODEL_JOB_MAX_JOURNAL_BYTES) {
                    throw new Error(`Model job journal exceeded max size (${MODEL_JOB_MAX_JOURNAL_BYTES} bytes)`);
                }
                const ok = ws.write(chunk);
                job.bytesWritten += chunk.length;
                notifyJobWaiters(job);
                if (!ok) await once(ws, 'drain');
            }
            if (writeError) throw writeError;
            if (job.controller.signal.aborted) {
                const abortError = new Error('Model job aborted');
                abortError.name = 'AbortError';
                throw abortError;
            }
        } catch (err) {
            error = writeError ?? err;
        } finally {
            consumingUpstream = false;
            // end() can signal completion before the file-close error arrives.
            ws.end();
            await journalFinished;
            if (!error && writeError) error = writeError;
            const status = !error ? 'done'
                : (error.name === 'AbortError' || job.controller.signal.aborted) ? 'aborted'
                : 'failed';
            const message = status === 'failed' ? String(error?.message || error) : null;
            let retryMs = 100;
            while (db.open) {
                try {
                    stmtFinalize.run(status, message, Date.now(), job.bytesWritten, job.id);
                    break;
                } catch (err) {
                    job.finalizeError = err;
                    (opts.logger || console).error('[model-jobs] Failed to finalize ' + job.id, err);
                    notifyJobWaiters(job);
                    await sleep(retryMs);
                    retryMs = Math.min(30000, retryMs * 2);
                }
            }
            activeJobs.delete(job.id);
            notifyJobWaiters(job);
        }
    }

    // Create a job and fire the upstream request immediately. `arg.headers`
    // (which carry the provider auth) are consumed here and never persisted.
    // Returns { jobId } or throws { httpStatus, message } style errors are
    // left to the route layer — this returns { error, status } instead.
    function createJob(arg) {
        const chatId = typeof arg.chatId === 'string' ? arg.chatId : '';
        if (!chatId) {
            return { error: 'chatId is required', httpStatus: 400 };
        }
        const targetUrl = typeof arg.targetUrl === 'string' ? arg.targetUrl.trim() : '';
        let parsedTarget;
        try {
            parsedTarget = new URL(targetUrl);
        } catch {
            return { error: 'Invalid target URL', httpStatus: 400 };
        }
        if (parsedTarget.protocol !== 'http:' && parsedTarget.protocol !== 'https:') {
            return { error: 'Invalid target URL', httpStatus: 400 };
        }
        const hostNoBrackets = parsedTarget.hostname.toLowerCase().replace(/^\[|\]$/g, '');
        if (hostNoBrackets === '169.254.169.254'
            || hostNoBrackets === '::ffff:169.254.169.254'
            || hostNoBrackets === '::ffff:a9fe:a9fe') {
            return { error: 'Invalid target URL', httpStatus: 400 };
        }
        // LLM generation requests are always POST with an optional pre-serialized
        // string body (jobFetch stringifies before sending) — reject anything else.
        const method = typeof arg.method === 'string' ? arg.method.toUpperCase() : 'POST';
        if (method !== 'POST') {
            return { error: 'Invalid method', httpStatus: 400 };
        }
        if (arg.body !== undefined && arg.body !== null && typeof arg.body !== 'string') {
            return { error: 'Body must be a string', httpStatus: 400 };
        }
        const kind = arg.kind === 'aux' ? 'aux' : 'main';
        const charId = typeof arg.ownerCharId === 'string' && arg.ownerCharId ? arg.ownerCharId : null;
        if (typeof arg.generationId === 'string' && arg.generationId && isGenerationCancelled(arg.generationId, chatId, charId)) {
            return { error: 'Generation was already cancelled', httpStatus: 409, aborted: true };
        }
        let bodyBuffer;
        if (typeof arg.body === 'string') {
            bodyBuffer = Buffer.from(arg.body, 'utf-8');
        }

        const jobId = nodeCrypto.randomUUID();
        const job = {
            id: jobId,
            controller: new AbortController(),
            bytesWritten: 0,
            waiters: []
        };
        // Open the journal before commit so an I/O failure rolls back admission.
        try {
            const conflict = db.transaction(() => {
                const running = kind === 'main' && stmtRunningForOwner.get(chatId, charId);
                if (running) {
                    return { error: 'A job is already running for this chat or character', httpStatus: 409,
                        jobId: running.id, generationId: running.generation_id, chatId: running.chat_id };
                }
                stmtInsert.run(
                    jobId,
                    chatId,
                    charId,
                    typeof arg.generationId === 'string' ? arg.generationId : null,
                    typeof arg.adapterKind === 'string' ? arg.adapterKind : null,
                    typeof arg.model === 'string' ? arg.model.slice(0, 128) : null,
                    typeof arg.modelLabel === 'string' ? arg.modelLabel.slice(0, 128) : null,
                    parsedTarget.origin + parsedTarget.pathname,
                    kind,
                    arg.streaming ? 1 : 0,
                    Number.isFinite(arg.inputTokens) ? Math.max(0, Math.round(arg.inputTokens)) : null,
                    Number.isFinite(arg.outputTokens) ? Math.max(0, Math.round(arg.outputTokens)) : null,
                    Number.isFinite(arg.maxContext) ? Math.max(0, Math.round(arg.maxContext)) : null,
                    Date.now()
                );
                job.fd = fs.openSync(journalPath(jobId), 'wx');
            }).immediate();
            if (conflict) return conflict;
        } catch (err) {
            if (job.fd !== undefined) {
                fs.closeSync(job.fd);
                deleteJobFiles(jobId);
            }
            throw err;
        }
        activeJobs.set(jobId, job);

        const runPromise = runJob(job, {
            targetUrl,
            method,
            headers: normalizeUpstreamHeaders(arg.headers),
            bodyBuffer,
            timeoutMs: normalizeTimeoutMs(Number(arg.timeoutMs))
        }).catch((err) => {
            // runJob finalizes its own errors; this only guards the guard.
            if (opts.logger) opts.logger.error('[model-jobs] runJob crashed', err);
        });
        return { jobId, runPromise };
    }

    function preflightClaimJob(jobId) {
        const row = stmtGet.get(jobId);
        if (!row) return { error: 'Job not found', httpStatus: 404 };
        if (activeJobs.get(jobId)?.finalizeError) throw activeJobs.get(jobId).finalizeError;
        if (row.status === 'running') return { error: 'Job is still running', httpStatus: 409 };
        return { job: { kind: row.kind, chatId: row.chat_id, ownerCharId: row.char_id ?? null } };
    }

    function claimJob(jobId) {
        const row = stmtGet.get(jobId);
        if (!row) return { error: 'Job not found', httpStatus: 404 };
        if (activeJobs.get(jobId)?.finalizeError) throw activeJobs.get(jobId).finalizeError;
        if (row.status === 'running') return { error: 'Job is still running', httpStatus: 409 };
        stmtClaim.run(jobId);
        return { success: true };
    }

    const changeJob = db.transaction((jobId, deleteTerminal) => {
        const row = stmtGet.get(jobId);
        if (!row) return { error: 'Job not found', httpStatus: 404 };
        if (row.status === 'running') {
            const active = activeJobs.get(jobId);
            stmtCancel.run(Date.now(), active?.bytesWritten ?? row.bytes, jobId);
            return deleteTerminal ? { success: true, aborted: true }
                : { success: true, status: 'aborted', aborted: true };
        }
        if (deleteTerminal) {
            stmtDelete.run(jobId);
            return { success: true, deleted: true };
        }
        return { success: true, status: row.status, aborted: false };
    });

    function cancelOrDeleteJob(jobId, deleteTerminal) {
        const result = changeJob.immediate(jobId, deleteTerminal);
        if (result.aborted || result.deleted) {
            const active = activeJobs.get(jobId);
            if (active) {
                active.finalizeError = null;
                active.controller.abort();
                notifyJobWaiters(active);
            }
        }
        if (result.deleted) deleteJobFiles(jobId);
        return result;
    }

    function deleteJob(jobId) {
        return cancelOrDeleteJob(jobId, true);
    }

    const cancelGenerationTx = db.transaction((generationId, chatId, ownerCharId) => {
        const rows = ownerCharId
            ? stmtRunningByGenChatChar.all(generationId, chatId, ownerCharId)
            : stmtRunningByGenChat.all(generationId, chatId);
        const endedAt = Date.now();
        const abortedIds = [];
        for (const row of rows) {
            const active = activeJobs.get(row.id);
            stmtCancel.run(endedAt, active?.bytesWritten ?? row.bytes, row.id);
            abortedIds.push(row.id);
        }
        return abortedIds;
    });

    function cancelJobsByGeneration(arg) {
        const generationId = typeof arg?.generationId === 'string' && arg.generationId ? arg.generationId : '';
        const chatId = typeof arg?.chatId === 'string' && arg.chatId ? arg.chatId : '';
        if (!generationId || !chatId) {
            return { error: 'generationId and chatId are required', httpStatus: 400 };
        }
        const ownerCharId = typeof arg?.ownerCharId === 'string' && arg.ownerCharId ? arg.ownerCharId : '';
        recordCancelledGeneration(generationId, chatId, ownerCharId);
        const abortedIds = cancelGenerationTx.immediate(generationId, chatId, ownerCharId);
        for (const id of abortedIds) {
            const active = activeJobs.get(id);
            if (active) {
                active.finalizeError = null;
                active.controller.abort();
                notifyJobWaiters(active);
            }
        }
        return { success: true, aborted: abortedIds.length, abortedIds };
    }

    // Journal replay + live tail as one plain HTTP streaming response.
    // Loop: read until EOF → if job terminal, re-stat once and drain any bytes
    // appended between the EOF read and the terminal check → end. If still
    // running, sleep and read again. Race-free because runJob() only flips the
    // status to terminal after its final write, so once we observe terminal
    // the file size is final.
    async function streamJob(jobId, res) {
        let row = stmtGet.get(jobId);
        if (!row) {
            res.status(404).send({ error: 'Job not found' });
            return;
        }
        let clientGone = false;
        res.on('close', () => { clientGone = true; });

        // Wait for the upstream response headers before sending ours, so the
        // client can mirror status/content-type — same as a fetch awaiting
        // headers. Bounded: the job goes terminal on upstream failure/timeout.
        while (!clientGone && row && row.status === 'running' && row.upstream_status == null && activeJobs.has(jobId)) {
            if (activeJobs.get(jobId)?.finalizeError) throw activeJobs.get(jobId).finalizeError;
            await waitForJobEvent(jobId);
            row = stmtGet.get(jobId);
        }
        if (clientGone) return;
        if (!row) {
            if (!res.headersSent) res.status(404).send({ error: 'Job not found' });
            return;
        }
        res.status(200);
        res.set('content-type', row.content_type || 'application/octet-stream');
        // no-transform keeps the compression middleware (and any proxy) from
        // buffering/recoding the stream — journal bytes must pass unchanged.
        res.set('cache-control', 'no-cache, no-transform');
        res.set('x-accel-buffering', 'no');
        res.set('x-model-job-id', row.id);
        res.set('x-model-job-status', row.status);
        if (row.upstream_status != null) {
            res.set('x-model-job-upstream-status', String(row.upstream_status));
        }
        res.flushHeaders();

        const filePath = journalPath(jobId);
        let fh;
        try {
            fh = await fsp.open(filePath, 'r');
        } catch {
            // Journal may not exist yet (job failed before the upstream
            // connected, or was created microseconds ago) — treat as empty.
            res.end();
            return;
        }
        try {
            let offset = 0;
            let sawTerminal = false;
            while (!clientGone) {
                // Fresh buffer per read: res.write() retains the buffer until
                // the socket flushes it, so a shared scratch buffer would be
                // corrupted by the next read. Not reused → subarray is safe.
                const buf = Buffer.allocUnsafe(64 * 1024);
                const { bytesRead } = await fh.read(buf, 0, buf.length, offset);
                if (bytesRead > 0) {
                    offset += bytesRead;
                    const ok = res.write(buf.subarray(0, bytesRead));
                    if (!ok && !clientGone) {
                        // 'drain' never fires if the client disconnects mid-wait
                        // — clean up every listener on settlement to avoid leaks or unhandled errors.
                        await new Promise((resolve) => {
                            function done() {
                                res.removeListener('drain', done);
                                res.removeListener('close', done);
                                res.removeListener('error', done);
                                resolve();
                            }
                            res.once('drain', done);
                            res.once('close', done);
                            res.once('error', done);
                        });
                    }
                    continue;
                }
                if (sawTerminal) break;
                if (activeJobs.get(jobId)?.finalizeError) throw activeJobs.get(jobId).finalizeError;
                if (!activeJobs.has(jobId)) {
                    // Terminal — one more read pass catches bytes appended
                    // between our EOF read and this status check.
                    sawTerminal = true;
                    continue;
                }
                // Wait for the writer's notify (journal bytes or terminal);
                // the fallback timeout is only a safety net.
                await waitForJobEvent(jobId);
            }
        } finally {
            await fh.close();
        }
        res.end();
    }

    // Express wiring. `auth(req, res)` must behave like server.cjs
    // checkProxyAuth: send its own error response and return false on failure.
    function registerRoutes(app, { auth }) {
        const asyncHandler = (fn) => (req, res, next) => Promise.resolve(fn(req, res, next)).catch(next);

        app.post('/api/model-jobs', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const result = createJob({
                targetUrl: req.body?.targetUrl,
                method: req.body?.method,
                headers: req.body?.headers,
                body: req.body?.body,
                chatId: req.body?.chatId,
                ownerCharId: req.body?.ownerCharId,
                generationId: req.body?.generationId,
                adapterKind: req.body?.adapterKind,
                model: req.body?.model,
                modelLabel: req.body?.modelLabel,
                inputTokens: req.body?.inputTokens,
                outputTokens: req.body?.outputTokens,
                maxContext: req.body?.maxContext,
                kind: req.body?.kind,
                streaming: !!req.body?.streaming,
                timeoutMs: req.body?.timeoutMs
            });
            if (result.error) {
                const payload = { error: result.error, jobId: result.jobId, generationId: result.generationId, chatId: result.chatId };
                if (result.aborted !== undefined) payload.aborted = result.aborted;
                res.status(result.httpStatus).send(payload);
                return;
            }
            res.send({ jobId: result.jobId });
        }));

        app.get('/api/model-jobs', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            if (typeof req.query.generationId === 'string' && req.query.generationId) {
                const chatId = typeof req.query.chatId === 'string' && req.query.chatId ? req.query.chatId : null;
                return res.send({ jobs: findJobsByGeneration(req.query.generationId, chatId) });
            }
            if (req.query.snapshot === '1') return res.send(snapshotJobs());
            const filter = req.query.active ? 'active' : req.query.unclaimed ? 'unclaimed' : null;
            const jobs = listJobs(filter);
            if (!jobs) {
                res.status(400).send({ error: 'active=1 or unclaimed=1 filter is required' });
                return;
            }
            res.send({ jobs });
        }));

        app.post('/api/model-jobs/cancel', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const result = cancelJobsByGeneration({
                generationId: req.body?.generationId,
                chatId: req.body?.chatId,
                ownerCharId: req.body?.ownerCharId,
            });
            if (result.error) return res.status(result.httpStatus).send({ error: result.error });
            res.send(result);
        }));

        app.get('/api/model-jobs/:id/stream', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            await streamJob(req.params.id, res);
        }));

        app.get('/api/model-jobs/:id', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const job = getJob(req.params.id);
            if (!job) {
                res.status(404).send({ error: 'Job not found' });
                return;
            }
            res.send(job);
        }));

        app.post('/api/model-jobs/:id/cancel', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const result = cancelOrDeleteJob(req.params.id, false);
            if (result.error) return res.status(result.httpStatus).send({ error: result.error });
            res.send(result);
        }));

        app.post('/api/model-jobs/:id/claim', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const preflight = preflightClaimJob(req.params.id);
            if (preflight.error) {
                res.status(preflight.httpStatus).send({ error: preflight.error });
                return;
            }
            if (typeof opts.flushBeforeClaim === 'function') {
                try {
                    await opts.flushBeforeClaim({
                        ...preflight.job,
                        claimReason: typeof req.body?.reason === 'string' ? req.body.reason : undefined,
                        claimOwnerCharId: typeof req.body?.ownerCharId === 'string' && req.body.ownerCharId.trim()
                            ? req.body.ownerCharId.trim()
                            : undefined,
                    });
                } catch (err) {
                    if (err && err.httpStatus) {
                        const payload = { error: err.message };
                        if (err.code) payload.code = err.code;
                        res.status(err.httpStatus).send(payload);
                        return;
                    }
                    throw err;
                }
            }
            const result = claimJob(req.params.id);
            if (result.error) {
                res.status(result.httpStatus).send({ error: result.error });
                return;
            }
            res.send(result);
        }));

        app.delete('/api/model-jobs/:id', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const result = deleteJob(req.params.id);
            if (result.error) {
                res.status(result.httpStatus).send({ error: result.error });
                return;
            }
            res.send(result);
        }));

        app.post('/api/pending-sends', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const result = registerPendingSend({
                chatId: req.body?.chatId,
                generationId: req.body?.generationId,
                ownerCharId: req.body?.ownerCharId,
                userMessageId: req.body?.userMessageId,
            });
            if (result.error) {
                res.status(result.httpStatus).send({ error: result.error });
                return;
            }
            res.send(result);
        }));

        app.get('/api/pending-sends', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            res.send({
                pendingSends: listPendingSends({
                    chatId: typeof req.query.chatId === 'string' ? req.query.chatId : undefined,
                    ownerCharId: typeof req.query.ownerCharId === 'string' ? req.query.ownerCharId : undefined,
                    generationId: typeof req.query.generationId === 'string' ? req.query.generationId : undefined,
                    userMessageId: typeof req.query.userMessageId === 'string' ? req.query.userMessageId : undefined,
                }),
            });
        }));

        app.delete('/api/pending-sends/:chatId', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const owner = typeof req.query.ownerCharId === 'string' ? req.query.ownerCharId : null;
            const gen = typeof req.query.generationId === 'string' ? req.query.generationId : null;
            const userMessageId = typeof req.query.userMessageId === 'string' ? req.query.userMessageId : null;
            const createdAt = parseOptionalCreatedAt(req.query.createdAt);
            if (Number.isNaN(createdAt)) {
                return res.status(400).send({ error: 'Invalid createdAt' });
            }
            res.send(clearPendingSend(req.params.chatId, gen, owner, userMessageId, createdAt));
        }));

        app.post('/api/pending-sends/:chatId/claim', asyncHandler(async (req, res) => {
            if (!await auth(req, res)) return;
            const generationId = typeof req.body?.generationId === 'string' ? req.body.generationId : null;
            const queryGen = typeof req.query.generationId === 'string' ? req.query.generationId : null;
            if (generationId != null && queryGen != null && generationId !== queryGen) {
                return res.status(400).send({ error: 'Conflicting generationId' });
            }
            const bodyOwner = typeof req.body?.ownerCharId === 'string' ? req.body.ownerCharId : null;
            const queryOwner = typeof req.query.ownerCharId === 'string' ? req.query.ownerCharId : null;
            if (bodyOwner != null && queryOwner != null && bodyOwner !== queryOwner) {
                return res.status(400).send({ error: 'Conflicting ownerCharId' });
            }
            const bodyMsg = typeof req.body?.userMessageId === 'string' ? req.body.userMessageId : null;
            const queryMsg = typeof req.query.userMessageId === 'string' ? req.query.userMessageId : null;
            if (bodyMsg != null && queryMsg != null && bodyMsg !== queryMsg) {
                return res.status(400).send({ error: 'Conflicting userMessageId' });
            }
            const bodyCreatedAt = parseOptionalCreatedAt(req.body?.createdAt);
            if (Number.isNaN(bodyCreatedAt)) {
                return res.status(400).send({ error: 'Invalid createdAt' });
            }
            const queryCreatedAt = parseOptionalCreatedAt(req.query.createdAt);
            if (Number.isNaN(queryCreatedAt)) {
                return res.status(400).send({ error: 'Invalid createdAt' });
            }
            if (bodyCreatedAt != null && queryCreatedAt != null && bodyCreatedAt !== queryCreatedAt) {
                return res.status(400).send({ error: 'Conflicting createdAt' });
            }
            res.send(claimPendingSend(
                req.params.chatId,
                generationId ?? queryGen,
                bodyOwner ?? queryOwner,
                bodyMsg ?? queryMsg,
                bodyCreatedAt ?? queryCreatedAt
            ));
        }));
    }

    // Boot: fail any jobs left 'running' by a previous process.
    markRunningJobsFailed();
    db.exec(`
        CREATE UNIQUE INDEX IF NOT EXISTS idx_running_main_chat ON model_jobs(chat_id)
        WHERE kind = 'main' AND status = 'running';
        CREATE UNIQUE INDEX IF NOT EXISTS idx_running_main_char ON model_jobs(char_id)
        WHERE kind = 'main' AND status = 'running' AND char_id IS NOT NULL;
    `);

    // Rotation runs out-of-band (boot + a modest interval) rather than on the
    // createJob hot path — the two full-scan queries don't belong per-insert.
    cleanupTerminalJobs();
    const cleanupTimer = setInterval(cleanupTerminalJobs, MODEL_JOB_CLEANUP_INTERVAL_MS);
    cleanupTimer.unref();

    return {
        registerRoutes,
        createJob,
        getJob,
        listJobs,
        claimJob,
        deleteJob,
        streamJob,
        registerPendingSend,
        clearPendingSend,
        claimPendingSend,
        listPendingSends,
        markRunningJobsFailed,
        cleanupTerminalJobs,
        journalPath,
        close: () => {
            clearInterval(cleanupTimer);
            db.close();
        }
    };
}

module.exports = { createModelJobs, normalizeUpstreamHeaders, requestUpstreamStream };
