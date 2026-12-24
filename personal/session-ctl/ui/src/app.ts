import {
  App,
  applyDocumentTheme,
} from '@modelcontextprotocol/ext-apps/app-with-deps';

interface DeviceSnapshot {
  serial?: string | null;
  transport?: string;
  adb_state?: string;
  unlocked?: boolean;
  stayon?: boolean;
  skin_temp_c?: number | null;
  winlator_running?: boolean;
  winlator_packages?: string[];
  foreground_package?: string;
  foreground_activity?: string;
  on_home_screen?: boolean;
  screen_brightness_mode?: number | null;
  screen_brightness?: number | null;
  running_game_exes?: string[];
  steam_running?: boolean;
  base_apk_sha256?: string | null;
  apk_package?: string;
  apk_label?: string;
  apk_detail?: string;
  probed_at_utc?: string;
  paused_by_user?: boolean;
  paused_holder_conv_id?: string | null;
  thermal_warning?: boolean;
  active_lease_game_name?: string;
  cooling_for_queue?: boolean;
  manual_hold_until_ms?: number;
  manual_hold_remaining_s?: number;
  manual_hold_reason?: string;
  phone_state?: string;
  phone_state_label?: string;
  phone_state_detail?: string;
  phone_game_name?: string;
}

interface ChatRow {
  conv_id: string;
  title: string;
  project_id: string;
  mode: string;
  bucket: string;
  needs_human_reason: string;
  needs_human_dedup_key: string;
  daily_auto_turns?: number;
  daily_auto_subagents?: number;
  last_activity_ms?: number;
  last_turn_ms?: number;
  pinned?: number;
  user_note?: string;
  audit_verdict?: string;
  audit_summary?: string;
  audit_at_ms?: number;
  wait_after_conv_id?: string;
  wait_after_reason?: string;
  running_subagents?: number;
  running_bg_tasks?: number;
}

interface AuditStatus {
  running?: boolean;
  phase?: string;
  started_at_ms?: number;
  elapsed_s?: number;
  timeout_s?: number;
  step_count?: number;
  last_updated_count?: number;
  last_at_ms?: number;
  last_error?: string;
}

interface LeaseRow {
  lease_id: string;
  resource_id: string;
  conv_id: string;
  root_conv_id?: string;
  state: string;
  priority?: number;
  tracked_pids_json: string;
  game_name?: string;
  manual_hold_until_ms?: number;
  manual_hold_reason?: string;
  manual_hold_remaining_s?: number;
  first_device_use_ms?: number;
  start_use_elapsed_s?: number;
  start_use_timeout_s?: number;
  yielding_for_conv_id?: string;
  yielding_for_title?: string;
  yield_remaining_s?: number;
}

interface RuleRow {
  rule_id: string;
  name: string;
  enforcement: string;
  category: string;
  scope: string;
  template_type: string;
  params_json: string;
  prompt_text: string;
  enabled: number;
  locked: number;
  preset_pack: string;
}

interface ReceiptRow {
  receipt_id: string;
  conv_id: string;
  decision_summary: string;
  tradeoff_summary: string;
  target_ref: string;
  status: string;
}

interface IncidentRow {
  incident_id: number;
  dedup_key: string;
  kind: string;
  summary: string;
  affected_conv_ids_json?: string;
  state: string;
}

interface AuditRow {
  seq: number;
  ts_ms: number;
  conv_id: string;
  event: string;
  detail_json: string;
}

interface SnapshotData {
  device?: DeviceSnapshot;
  chats?: ChatRow[];
  leases?: LeaseRow[];
  rules?: RuleRow[];
  receipts?: ReceiptRow[];
  incidents?: IncidentRow[];
  audit?: AuditRow[];
  audit_status?: AuditStatus;
  demoted?: string[];
  skipped_pinned?: number;
  skipped_active_lease?: number;
  audited?: number;
  deep_started?: boolean;
  deep_running?: boolean;
  error?: string;
}

const app = new App({ name: 'Session Control', version: '0.1.0' }, {});
const IDLE_DEFAULT_LIMIT = 10;

let currentTab = 'sessions';
let showExempt = false;
let showAllIdle = false;
let searchQuery = '';
let staleThresholdHours = 24;
let auditNotice = '';
let auditNoticeIsError = false;
let inFlight = false;
let hasLoadedOnce = false;
let lastSnapshotSig = '';
let latest: SnapshotData = {};

function esc(val: unknown): string {
  return String(val ?? '')
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;');
}

function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

function formatLocalTime(tsMs: number): string {
  if (!tsMs || !Number.isFinite(tsMs)) return '--:--:--';
  const d = new Date(tsMs);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

function effectiveTurnMs(chat: ChatRow): number {
  if (chat.last_turn_ms && chat.last_turn_ms > 0) return chat.last_turn_ms;
  return chat.last_activity_ms || 0;
}

function ageHours(chat: ChatRow): number {
  const ts = effectiveTurnMs(chat);
  if (!ts) return 0;
  return Math.max(0, (Date.now() - ts) / 3_600_000);
}

function formatAge(chat: ChatRow): string {
  const ts = effectiveTurnMs(chat);
  if (!ts) return 'unknown age';
  const mins = Math.max(0, Math.round((Date.now() - ts) / 60_000));
  if (mins < 2) return 'just now';
  if (mins < 60) return `${mins}m ago`;
  const hrs = mins / 60;
  if (hrs < 48) return `${hrs < 10 ? hrs.toFixed(1) : Math.round(hrs)}h ago`;
  return `${(hrs / 24).toFixed(1)}d ago`;
}

function isEnrolled(chat: ChatRow): boolean {
  return chat.mode === 'supervised' || chat.mode === 'autopilot';
}

function isEnrolledStale(chat: ChatRow): boolean {
  return isEnrolled(chat) && !chat.pinned && ageHours(chat) >= staleThresholdHours;
}

function renderVerdictTag(chat: ChatRow, suppressActive = false): string {
  const v = (chat.audit_verdict || '').toLowerCase();
  const tags: string[] = [];
  if (v === 'waiting_phone' && !suppressActive) {
    tags.push('<span class="tag verdict-drop">WAITING ON PHONE</span>');
  } else if (v === 'superseded') tags.push('<span class="tag verdict-drop">SUPERSEDED</span>');
  else if (v === 'done') tags.push('<span class="tag locked">DONE</span>');
  else if (v === 'stale') tags.push('<span class="tag verdict-drop">STALE</span>');
  else if (v === 'needs_input') tags.push('<span class="tag verdict-drop">NEEDS INPUT</span>');
  else if (v === 'ready' && !suppressActive) tags.push('<span class="tag verdict-ok">READY</span>');
  else if (v === 'active' && !suppressActive) tags.push('<span class="tag verdict-ok">ACTIVE</span>');
  if (
    isEnrolledStale(chat) &&
    v !== 'waiting_phone' &&
    v !== 'stale' &&
    v !== 'superseded' &&
    v !== 'done'
  ) {
    tags.push(`<span class="tag verdict-drop">&gt;${staleThresholdHours}h STALE</span>`);
  }
  return tags.join(' ');
}

function renderPinButton(chat: ChatRow): string {
  const pinned = Boolean(chat.pinned);
  const label = chat.title || chat.conv_id.slice(0, 8);
  return `<button type="button" class="btn-pin ${pinned ? 'is-pinned' : ''}" aria-pressed="${pinned}" aria-label="${pinned ? 'Unpin' : 'Pin'} ${esc(label)}" data-pin-conv="${esc(chat.conv_id)}" data-pin-next="${pinned ? '0' : '1'}">${pinned ? 'Pinned' : 'Pin'}</button>`;
}

function renderNoteInput(chat: ChatRow): string {
  const label = chat.title || chat.conv_id.slice(0, 8);
  const note = chat.user_note || '';
  return `<input type="text" class="note-input" maxlength="240" aria-label="Note for ${esc(label)}" data-note-conv="${esc(chat.conv_id)}" data-note-orig="${esc(note)}" value="${esc(note)}" placeholder="Why pinned or note..." />`;
}

function renderModeWithDrop(chat: ChatRow): string {
  const v = (chat.audit_verdict || '').toLowerCase();
  const suggestDrop =
    isEnrolled(chat) &&
    !chat.pinned &&
    v !== 'waiting_phone' &&
    (isEnrolledStale(chat) || v === 'superseded' || v === 'done' || v === 'stale');
  return `
    <div class="mode-cell-stack">
      ${renderModeSelect(chat)}
      ${suggestDrop ? `<button type="button" class="btn-danger-outline btn-compact" data-drop-conv="${esc(chat.conv_id)}" title="Demote to Unmanaged">Drop</button>` : ''}
    </div>
  `;
}

function formatAuditPhase(phase: string | undefined): string {
  switch (phase) {
    case 'building_prompt':
      return 'Collecting transcripts & git history';
    case 'creating_chat':
      return 'Starting disposable Flash chat';
    case 'waiting_flash':
      return 'Waiting for Flash verdicts';
    case 'parsing':
      return 'Applying parsed verdicts';
    default:
      return 'Running deep Flash audit';
  }
}

function renderAuditBar(allChats: ChatRow[]): string {
  const enrolled = allChats.filter((c) => isEnrolled(c));
  const pinnedCount = allChats.filter((c) => Boolean(c.pinned)).length;
  const staleEnrolled = enrolled.filter((c) => isEnrolledStale(c)).length;
  const st = latest.audit_status || {};
  const running = Boolean(st.running);
  const timeoutS = st.timeout_s && st.timeout_s > 0 ? st.timeout_s : 90;
  const elapsedS = running ? Math.max(0, st.elapsed_s ?? 0) : 0;
  const steps = st.step_count ?? 0;
  const progressPct = running ? Math.min(96, Math.max(6, Math.round((elapsedS / timeoutS) * 100))) : 0;

  let statusLine = '';
  let statusCls = '';
  if (running) {
    statusLine = `Deep Flash audit: ${formatAuditPhase(st.phase)} (${elapsedS}s / ${timeoutS}s, ${steps} step${steps === 1 ? '' : 's'})...`;
  } else if (st.last_error) {
    statusLine = `Deep Flash audit failed: ${st.last_error}`;
    statusCls = 'error';
  } else if (auditNotice) {
    statusLine = auditNotice;
    statusCls = auditNoticeIsError ? 'error' : 'ok';
  } else if (st.phase === 'done' && st.last_at_ms) {
    const cnt = st.last_updated_count ?? allChats.length;
    statusLine = `Deep Flash audit completed at ${formatLocalTime(st.last_at_ms)} (${cnt} chats updated).`;
    statusCls = 'ok';
  } else if (st.last_at_ms) {
    statusLine = `Last audit completed at ${formatLocalTime(st.last_at_ms)}.`;
  } else {
    statusLine = 'Run Audit All for instant 0-token age/git checks, or Deep Audit (Flash) for semantic overlap.';
  }

  return `
    <section class="audit-bar" aria-label="Chat audit and stale cleanup controls">
      <div class="audit-bar-row">
        <div class="audit-group">
          <button type="button" id="btn-audit-fast" class="btn-secondary btn-compact" ${running ? 'disabled' : ''}>Audit All (0 tokens)</button>
          <button type="button" id="btn-audit-deep" class="btn-secondary btn-compact" ${running ? 'disabled' : ''}>
            ${running ? `Auditing (${elapsedS}s)...` : 'Deep Audit (Flash)'}
          </button>
        </div>
        <div class="audit-group">
          <label for="stale-hours-input" class="muted">Drop enrolled older than</label>
          <input id="stale-hours-input" type="number" min="1" max="720" step="1" value="${staleThresholdHours}" />
          <span class="muted">h</span>
          <button type="button" id="btn-bulk-demote" class="btn-danger-outline btn-compact">
            Drop &gt; ${staleThresholdHours}h (${staleEnrolled})
          </button>
        </div>
      </div>
      ${
        running
          ? `<div class="audit-progress-track" role="progressbar" aria-label="Deep audit progress" aria-valuenow="${elapsedS}" aria-valuemin="0" aria-valuemax="${timeoutS}"><div class="audit-progress-fill" style="width:${progressPct}%"></div></div>`
          : ''
      }
      <div class="audit-meta-line ${statusCls}" aria-live="polite">
        <span>${esc(statusLine)}</span>
        <span class="mono">${enrolled.length} enrolled, ${pinnedCount} pinned (protected)</span>
      </div>
    </section>
  `;
}

function chatLabelById(convId: string): string {
  const found = (latest.chats || []).find((c) => c.conv_id === convId);
  if (found?.title) return found.title;
  return convId ? convId.slice(0, 8) : 'Unknown';
}

function summarizeHookRule(rule: RuleRow): string {
  let params: Record<string, unknown> = {};
  try {
    const parsed = JSON.parse(rule.params_json || '{}');
    if (parsed && typeof parsed === 'object') params = parsed as Record<string, unknown>;
  } catch {
    return `${rule.template_type}: ${rule.params_json}`;
  }
  switch (rule.template_type) {
    case 'resource_lease':
      return `${params.slots ?? 1} slot(s) on ${params.resource_id ?? 'resource'}${params.apk_package ? `, apk ${params.apk_package}` : ''}`;
    case 'pixel_idle_kill':
      return `Stop ${params.package_prefix ?? 'winlator'} after ${params.grace_s ?? 45}s idle`;
    case 'pixel_start_use_timeout':
      return `Auto-release Pixel lease if no device command starts within ${params.timeout_s ?? 120}s`;
    case 'pixel_screen_dim':
      return `Save brightness, dim to manual ${params.brightness ?? 1} on Pixel lease, restore on release/pause`;
    case 'pixel_thermal_cooldown':
      return `Trigger thermal recovery at ${params.warn_above_c ?? 40.0} C, cool to <${params.grant_below_c ?? 33.0} C`;
    case 'pixel_unplanned_autoresume':
      return params.enabled === false ? 'Auto-resume on reconnect off' : 'Auto-resume on unplanned disconnect or lock';
    case 'stuck_run_timeout':
      return `Idle timeout ${params.timeout_s ?? 600}s, hard cap ${params.max_lease_s ?? 3600}s`;
    case 'autopilot_turn_cap':
      return `${params.daily_turns ?? 20} turns/day, ${params.daily_subagents ?? 12} subagents/day, ${params.per_turn_invocations ?? 25} steps/turn`;
    case 'prearmed_egm_advance': {
      const stages = Array.isArray(params.allowed_stages) ? params.allowed_stages.join(', ') : '';
      return `Allowed stages: ${stages || 'none'}`;
    }
    case 'alert_debounce':
      return `Alert after ${params.blocked_seconds ?? 60}s blocked, snooze ${params.snooze_minutes ?? 30}m`;
    case 'safety_floor':
      return `Enforced in daemon (${String(params.invariant || rule.rule_id)})`;
    default:
      return `${rule.template_type} ${rule.params_json}`;
  }
}

function decodeResult(res: {
  structuredContent?: unknown;
  content?: Array<{ type?: string; text?: string }>;
}): SnapshotData {
  if (res.structuredContent && typeof res.structuredContent === 'object') {
    return res.structuredContent as SnapshotData;
  }
  const textBlock = (res.content || []).find(
    (b) => b.type === 'text' && typeof b.text === 'string',
  );
  if (textBlock?.text) {
    try {
      const parsed = JSON.parse(textBlock.text);
      if (parsed && typeof parsed === 'object') return parsed as SnapshotData;
    } catch {
      return { error: textBlock.text };
    }
  }
  return {};
}

function setBanner(msg: string): void {
  const box = document.getElementById('status-banner');
  const text = document.getElementById('status-banner-text');
  if (!box || !text) return;
  if (!msg) {
    box.classList.add('hidden');
    text.textContent = '';
    return;
  }
  text.textContent = msg;
  box.classList.remove('hidden');
}

function setConnState(label: string): void {
  const el = document.getElementById('conn-state');
  if (el) el.textContent = label;
}

async function callTool(
  name: string,
  args: Record<string, unknown> = {},
): Promise<SnapshotData | null> {
  try {
    const res = await app.callServerTool({ name, arguments: args });
    const sc = decodeResult(
      res as { structuredContent?: unknown; content?: Array<{ type?: string; text?: string }> },
    );
    if (res.isError || sc.error) {
      setBanner(sc.error || `Tool ${name} failed.`);
      setConnState('Error');
      return null;
    }
    setBanner('');
    return sc;
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    setBanner(`Daemon RPC failed (${name}): ${msg}`);
    setConnState('Disconnected');
    return null;
  }
}

async function refreshSnapshot(forceRender = false, syncRemote = false): Promise<void> {
  if (inFlight || (document.hidden && !forceRender)) return;
  inFlight = true;
  try {
    const data = await callTool('ctl_snapshot', syncRemote ? { refresh: true } : {});
    if (data) {
      applySnapshot(data, forceRender);
    }
  } finally {
    inFlight = false;
  }
}

function applySnapshot(data: SnapshotData, forceRender = false): void {
  const prevRunning = Boolean(latest.audit_status?.running);
  const nextRunning = Boolean(data.audit_status?.running);
  if (nextRunning || (prevRunning && !nextRunning)) {
    auditNotice = '';
    auditNoticeIsError = false;
  }
  hasLoadedOnce = true;
  latest = data;
  const now = new Date();
  setConnState(`Synced ${formatLocalTime(now.getTime())}`);
  const sig = JSON.stringify(data);
  if (!forceRender && sig === lastSnapshotSig) return;
  lastSnapshotSig = sig;
  render(forceRender);
}

function hasActiveLease(convId: string): boolean {
  return (latest.leases || []).some(
    (l) =>
      (l.conv_id === convId || l.root_conv_id === convId) &&
      (l.state === 'held' || l.state === 'reserved'),
  );
}

function hasQueuedPixelLease(convId: string): boolean {
  return (latest.leases || []).some(
    (l) =>
      l.resource_id === 'pixel' &&
      (l.conv_id === convId || l.root_conv_id === convId) &&
      (l.state === 'queued' || l.state === 'preempted'),
  );
}

function isActiveChat(chat: ChatRow): boolean {
  if (chat.bucket === 'needs_human') return false;
  return (
    chat.bucket === 'active' ||
    hasActiveLease(chat.conv_id) ||
    (chat.running_subagents || 0) > 0 ||
    (chat.running_bg_tasks || 0) > 0
  );
}

function waitingKinds(chat: ChatRow): {
  needsInput: boolean;
  waitingPhone: boolean;
  deferred: boolean;
} {
  if (isActiveChat(chat)) {
    return { needsInput: false, waitingPhone: false, deferred: false };
  }
  const v = (chat.audit_verdict || '').toLowerCase();
  const deferred = Boolean(chat.wait_after_conv_id);
  return {
    needsInput: chat.bucket === 'needs_human' || v === 'needs_input',
    waitingPhone:
      chat.bucket === 'auto_queued' || v === 'waiting_phone' || hasQueuedPixelLease(chat.conv_id),
    deferred,
  };
}

function isWaitingChat(chat: ChatRow): boolean {
  const k = waitingKinds(chat);
  return k.needsInput || k.waitingPhone || k.deferred;
}

function updateTabCounts(): void {
  const chats = latest.chats || [];
  const visibleChats = chats.filter((c) => showExempt || c.mode !== 'exempt');
  const incidents = latest.incidents || [];
  const rules = latest.rules || [];
  const receipts = latest.receipts || [];
  const attentionCount =
    incidents.length + visibleChats.filter((c) => isWaitingChat(c)).length;

  const attEl = document.getElementById('tab-count-attention');
  if (attEl) {
    attEl.textContent = String(attentionCount);
    attEl.classList.toggle('hidden', attentionCount === 0);
  }
  const rulesEl = document.getElementById('tab-count-rules');
  if (rulesEl) rulesEl.textContent = String(rules.length);

  const rcptEl = document.getElementById('tab-count-receipts');
  if (rcptEl) {
    rcptEl.textContent = String(receipts.length);
    rcptEl.classList.toggle('hidden', receipts.length === 0);
  }
}

function renderDeviceStrip(): void {
  const el = document.getElementById('device-strip');
  if (!el) return;
  const d = latest.device || {};
  const leases = latest.leases || [];
  const pixelActive = leases.find(
    (l) => l.resource_id === 'pixel' && (l.state === 'held' || l.state === 'reserved'),
  );
  const pixelQueued = leases.filter((l) => l.resource_id === 'pixel' && l.state === 'queued').length;
  const paused = Boolean(d.paused_by_user);
  const online = d.adb_state === 'device';

  el.classList.remove('state-paused', 'state-offline');
  if (paused) el.classList.add('state-paused');
  else if (!online) el.classList.add('state-offline');

  const dotCls = paused ? 'warn' : online ? '' : 'danger';
  const verdict = paused
    ? 'PHONE WORK PAUSED'
    : !online
      ? `PIXEL ${String(d.adb_state || 'OFFLINE').toUpperCase()}`
      : pixelActive
        ? 'PIXEL IN USE'
        : 'PIXEL READY';
  const ownerName = pixelActive ? chatLabelById(pixelActive.conv_id) : 'Free';
  const pinnedName = d.paused_holder_conv_id ? chatLabelById(d.paused_holder_conv_id) : '';
  const verdictSub = paused
    ? `Mac and arch-box chats keep running.${pinnedName ? ` Held at queue head: ${pinnedName}.` : ''}`
    : online
      ? `${String(d.transport || 'usb').toUpperCase()} serial ${d.serial || 'unassigned'}`
      : 'Connect and unlock Pixel to grant phone leases.';

  const tempStr = typeof d.skin_temp_c === 'number' ? `${d.skin_temp_c.toFixed(1)} C` : 'N/A';
  const tempCls = d.thermal_warning
    ? 'danger'
    : typeof d.skin_temp_c === 'number' && d.skin_temp_c >= 40
      ? 'danger'
      : typeof d.skin_temp_c === 'number' && d.skin_temp_c >= 33
        ? 'warn'
        : 'ok';
  const brSub =
    online && typeof d.screen_brightness === 'number'
      ? `Brightness ${d.screen_brightness} (${d.screen_brightness_mode === 0 ? 'manual' : 'auto'})`
      : '';
  const screenStr = online
    ? `${d.unlocked ? 'Unlocked' : 'Locked'}${d.stayon ? ' / Stay-on' : ''}`
    : 'Unavailable';
  const screenCls = !online ? 'danger' : d.unlocked ? 'ok' : 'warn';
  const apkLabel =
    d.apk_label || (d.base_apk_sha256 ? d.base_apk_sha256.slice(0, 8) : 'Not probed');
  const apkDetail =
    d.apk_detail ||
    (d.apk_package && d.base_apk_sha256
      ? `${d.apk_package} · ${d.base_apk_sha256.slice(0, 8)}`
      : '');

  const phoneStateCode = d.phone_state || (online ? (d.winlator_running ? 'winlator_on' : 'idle_home') : 'offline');
  const phoneStateLabel =
    d.phone_state_label ||
    (online ? (d.winlator_running ? 'Winlator ON' : 'Home (Idle)') : 'Offline');
  const phoneStateDetail =
    d.phone_state_detail ||
    (d.winlator_running && d.winlator_packages?.length ? d.winlator_packages.join(', ') : '');
  const phonePillCls =
    phoneStateCode === 'game_on'
      ? 'state-game'
      : phoneStateCode === 'winlator_on'
        ? 'state-winlator'
        : phoneStateCode === 'thermal_recovery'
          ? 'state-cooling'
          : phoneStateCode === 'offline'
            ? 'state-offline'
            : 'state-idle';
  const phoneValCls =
    phoneStateCode === 'game_on' || phoneStateCode === 'winlator_on'
      ? 'warn'
      : phoneStateCode === 'thermal_recovery'
        ? 'ok'
        : phoneStateCode === 'offline'
          ? 'danger'
          : '';

  const holdRemS = d.manual_hold_remaining_s || 0;
  const holdMins = holdRemS > 0 ? Math.max(1, Math.ceil(holdRemS / 60)) : 0;

  el.innerHTML = `
    ${paused ? '<div class="pause-ribbon"><span>USER_PAUSED active for Pixel and phone-waiting chats only.</span><span>Resume when you finish using the phone.</span></div>' : ''}
    <div class="deck-head">
      <div class="deck-verdict">
        <div class="verdict-row">
          <span class="status-dot ${dotCls}" aria-hidden="true"></span>
          <span class="verdict-title">${esc(verdict)}</span>
          ${online ? `<span class="phone-state-pill ${phonePillCls}">${esc(phoneStateLabel)}</span>` : ''}
          ${holdMins > 0 ? `<span class="tag verdict-ok" title="${esc(d.manual_hold_reason || 'Manual human test hold')}">MANUAL HOLD ${holdMins}m</span>` : ''}
        </div>
        <span class="verdict-sub">${esc(verdictSub)}</span>
      </div>
      <div class="deck-actions">
        <button type="button" id="btn-pause-toggle" class="${paused ? 'btn-accent' : 'btn-kill'}">
          ${paused ? 'Resume Phone Work' : 'Pause Phone Work'}
        </button>
        ${paused || pixelActive ? '<button type="button" id="btn-force-stop" class="btn-danger-outline">Force-Stop Phone</button>' : ''}
      </div>
    </div>
    <div class="telemetry-grid">
      <div class="metric-cell">
        <div class="metric-label">Owner</div>
        <div class="metric-val ${pixelActive ? 'warn' : 'ok'}">${esc(ownerName)}</div>
      </div>
      <div class="metric-cell">
        <div class="metric-label">Phone Queue</div>
        <div class="metric-val">${pixelQueued} waiting</div>
      </div>
      <div class="metric-cell">
        <div class="metric-label">Skin Temp</div>
        <div class="metric-val ${tempCls}">${esc(tempStr)}</div>
      </div>
      <div class="metric-cell">
        <div class="metric-label">Screen</div>
        <div class="metric-val ${screenCls}">${esc(screenStr)}</div>
        ${brSub ? `<div class="metric-sub">${esc(brSub)}</div>` : ''}
      </div>
      <div class="metric-cell">
        <div class="metric-label">Phone State</div>
        <div class="metric-val ${phoneValCls}">${esc(phoneStateLabel)}</div>
        ${phoneStateDetail ? `<div class="metric-sub">${esc(phoneStateDetail)}</div>` : ''}
      </div>
      <div class="metric-cell">
        <div class="metric-label">On-Device APK</div>
        <div class="metric-val">${esc(apkLabel)}</div>
        ${apkDetail ? `<div class="metric-sub">${esc(apkDetail)}</div>` : ''}
      </div>
    </div>
  `;

  document.getElementById('btn-pause-toggle')?.addEventListener('click', async (ev) => {
    const btn = ev.currentTarget as HTMLButtonElement;
    btn.disabled = true;
    await callTool(paused ? 'ctl_resume_phone' : 'ctl_pause_phone', {});
    await refreshSnapshot(true);
  });
  document.getElementById('btn-force-stop')?.addEventListener('click', async (ev) => {
    const btn = ev.currentTarget as HTMLButtonElement;
    btn.disabled = true;
    await callTool('ctl_force_stop_phone', {});
    await refreshSnapshot(true);
  });
}

function renderModeSelect(chat: ChatRow): string {
  const options = [
    ['unmanaged', 'Unmanaged'],
    ['supervised', 'Supervised'],
    ['autopilot', 'Autopilot'],
    ['exempt', 'Exempt'],
  ];
  return `
    <select aria-label="Mode for ${esc(chat.title || chat.conv_id)}" data-mode-conv="${esc(chat.conv_id)}">
      ${options.map(([val, label]) => `<option value="${val}" ${chat.mode === val ? 'selected' : ''}>${label}</option>`).join('')}
    </select>
  `;
}

function renderWaitingBand(waitingChats: ChatRow[], incidents: IncidentRow[]): string {
  const total = waitingChats.length + incidents.length;
  if (total === 0) {
    return `
      <section class="attention-clear" aria-label="Waiting status">
        <span><strong>00 Waiting</strong>. No open incidents, input requests, or phone-queued chats.</span>
      </section>
    `;
  }

  const ordered = [...waitingChats].sort((a, b) => {
    const ka = waitingKinds(a);
    const kb = waitingKinds(b);
    if (ka.needsInput !== kb.needsInput) return ka.needsInput ? -1 : 1;
    return 0;
  });
  const needsInputCount = ordered.filter((c) => waitingKinds(c).needsInput).length;
  const waitingPhoneCount = ordered.filter((c) => waitingKinds(c).waitingPhone).length;
  const deferredCount = ordered.filter((c) => waitingKinds(c).deferred).length;
  const summaryParts: string[] = [];
  if (incidents.length) summaryParts.push(`${incidents.length} incident${incidents.length === 1 ? '' : 's'}`);
  if (needsInputCount) summaryParts.push(`${needsInputCount} needs input`);
  if (waitingPhoneCount) summaryParts.push(`${waitingPhoneCount} waiting on phone`);
  if (deferredCount) summaryParts.push(`${deferredCount} deferred`);

  const prefix = 'Pre-armed EGM command ready (run in chat): ';
  const incRows = incidents
    .map((inc) => {
      let affectedIds: string[] = [];
      try {
        const parsed = JSON.parse(inc.affected_conv_ids_json || '[]');
        if (Array.isArray(parsed)) {
          affectedIds = parsed.filter((x): x is string => typeof x === 'string' && x.trim() !== '');
        }
      } catch {
        affectedIds = [];
      }
      const kindLabel = inc.kind.replaceAll('_', ' ');
      let headline = `<span>Incident #${inc.incident_id}: ${esc(kindLabel)}</span>`;
      let scopeMeta = '<span class="tag">Pixel / Daemon</span>';
      if (affectedIds.length === 1) {
        const cid = affectedIds[0];
        headline = `<span>${esc(chatLabelById(cid))}</span>`;
        scopeMeta = `<span class="tag">${esc(kindLabel.toUpperCase())}</span><span class="mono muted">#${inc.incident_id} · ${esc(cid.slice(0, 8))}</span>`;
      } else if (affectedIds.length > 1) {
        const names = affectedIds.slice(0, 4).map((cid) => `${chatLabelById(cid)} (${cid.slice(0, 8)})`);
        const extra = affectedIds.length > 4 ? ` +${affectedIds.length - 4}` : '';
        scopeMeta = `<span class="tag">Chats: ${esc(names.join(', ') + extra)}</span>`;
      }
      return `
      <div class="alert-row">
        <div class="alert-main">
          <div class="alert-title">
            ${headline}
            <span class="tag verdict-drop">INCIDENT</span>
            ${scopeMeta}
          </div>
          <div class="alert-reason">${esc(inc.summary)}</div>
        </div>
        <div class="alert-actions">
          <button type="button" class="btn-secondary btn-compact" data-dismiss-inc="${inc.incident_id}">Dismiss</button>
        </div>
      </div>
    `;
    })
    .join('');

  const chatRows = ordered
    .map((c) => {
      const k = waitingKinds(c);
      const tags: string[] = [];
      if (k.needsInput) {
        tags.push('<span class="tag verdict-drop">NEEDS INPUT</span>');
      }
      if (k.waitingPhone) {
        tags.push('<span class="tag verdict-drop">WAITING ON PHONE</span>');
        const qLease = (latest.leases || []).find(
          (l) => l.resource_id === 'pixel' && l.conv_id === c.conv_id && Boolean(l.game_name),
        );
        if (qLease?.game_name) {
          tags.push(`<span class="tag">${esc(qLease.game_name)}</span>`);
        }
      }
      if (k.deferred && c.wait_after_conv_id) {
        tags.push(`<span class="tag">AFTER ${esc(chatLabelById(c.wait_after_conv_id))}</span>`);
      }
      const deferPrefix =
        k.deferred && c.wait_after_conv_id
          ? `Waiting for ${chatLabelById(c.wait_after_conv_id)} to finish${c.wait_after_reason ? `: ${c.wait_after_reason}` : '.'}`
          : '';
      const rawReason =
        deferPrefix ||
        c.needs_human_reason ||
        c.audit_summary ||
        (k.waitingPhone ? 'Queued for Pixel phone access.' : 'Waiting for human input.');
      const isCmd = rawReason.startsWith(prefix);
      const cmd = isCmd ? rawReason.slice(prefix.length).trim() : '';
      return `
        <div class="alert-row ${c.pinned ? 'row-pinned' : ''}">
          <div class="alert-main">
            <div class="alert-title">
              <span>${esc(c.title || c.conv_id.slice(0, 8))}</span>
              ${tags.join(' ')}
              <span class="mono muted">${esc(formatAge(c))}</span>
            </div>
            <div class="alert-reason">${isCmd ? `Ready to run in chat: <code>${esc(cmd)}</code>` : esc(rawReason)}</div>
          </div>
          <div class="alert-actions">
            ${isCmd ? `<button type="button" class="btn-accent btn-compact" data-copy-cmd="${esc(cmd)}">Copy Command</button>` : ''}
            ${k.deferred ? `<button type="button" class="btn-secondary btn-compact" data-unblock-conv="${esc(c.conv_id)}">Unblock</button>` : ''}
            ${renderPinButton(c)}
            ${renderModeWithDrop(c)}
          </div>
        </div>
      `;
    })
    .join('');

  return `
    <section class="attention-band" aria-label="Waiting sessions and incidents">
      <div class="band-header">
        <div class="band-title-wrap">
          <span class="band-count">${pad2(total)}</span>
          <h2>Waiting</h2>
        </div>
        <span class="band-sub">${esc(summaryParts.join(', '))}</span>
      </div>
      <div class="alert-list">
        ${incRows}
        ${chatRows}
      </div>
    </section>
  `;
}

function renderActiveCard(active: ChatRow[]): string {
  if (!active.length) {
    return `
      <section class="dispatch-card">
        <div class="band-header">
          <div class="band-title-wrap">
            <span class="band-count">00</span>
            <h2>Active</h2>
          </div>
          <span class="band-sub">Running turns, subagents, background tasks, and held leases</span>
        </div>
        <div class="empty-box" style="border:none;border-radius:0;">
          No chats are currently running or holding a lease.
        </div>
      </section>
    `;
  }

  const hasTurnCap = (latest.rules || []).some(
    (r) => r.enforcement === 'hook' && r.template_type === 'autopilot_turn_cap' && Boolean(r.enabled),
  );
  const rows = active
    .map((c) => {
      const capText =
        c.mode === 'autopilot'
          ? hasTurnCap
            ? `${c.daily_auto_turns ?? 0} turns, ${c.daily_auto_subagents ?? 0} subagents`
            : 'Autopilot (uncapped)'
          : c.mode === 'supervised'
            ? 'Supervised'
            : c.mode === 'exempt'
              ? 'Exempt'
              : 'Unmanaged';
      const subCnt = c.running_subagents || 0;
      const bgCnt = c.running_bg_tasks || 0;
      const subTag =
        subCnt > 0
          ? `<span class="tag verdict-ok">${subCnt} SUBAGENT${subCnt === 1 ? '' : 'S'}</span>`
          : '';
      const bgTag =
        bgCnt > 0
          ? `<span class="tag verdict-ok">${bgCnt} BG TASK${bgCnt === 1 ? '' : 'S'}</span>`
          : '';
      return `
        <tr class="${c.pinned ? 'row-pinned' : ''}">
          <td data-label="Chat">
            <span class="chat-name">${esc(c.title || c.conv_id.slice(0, 8))}</span>
            <span class="chat-meta">
              <span class="tag verdict-ok">ACTIVE</span>
              ${subTag}
              ${bgTag}
              ${renderVerdictTag(c, true)}
              <span class="mono">${esc(formatAge(c))}</span>
              <span>${esc(capText)}</span>
            </span>
            ${c.audit_summary ? `<div class="audit-line">${esc(c.audit_summary)}</div>` : ''}
          </td>
          <td data-label="Pin" class="col-pin">${renderPinButton(c)}</td>
          <td data-label="Mode" class="col-action">${renderModeWithDrop(c)}</td>
        </tr>
      `;
    })
    .join('');

  return `
    <section class="dispatch-card table-good">
      <div class="band-header">
        <div class="band-title-wrap">
          <span class="band-count">${pad2(active.length)}</span>
          <h2>Active</h2>
        </div>
        <span class="band-sub">Running turns and held leases</span>
      </div>
      <table class="data-table">
        <thead><tr><th>Session</th><th class="col-pin">Pin</th><th class="col-action">Mode</th></tr></thead>
        <tbody>${rows}</tbody>
      </table>
    </section>
  `;
}

function renderLeasesCard(leases: LeaseRow[]): string {
  if (!leases.length) {
    return `
      <section class="dispatch-card">
        <div class="band-header">
          <div class="band-title-wrap">
            <span class="band-count">00</span>
            <h2>Active Leases</h2>
          </div>
          <span class="band-sub">Pixel, Gradle, and branch locks</span>
        </div>
        <div class="empty-box" style="border:none;border-radius:0;">
          All resources are free. Leases appear here when a chat runs ADB, Frida, scrcpy, or land.sh.
        </div>
      </section>
    `;
  }

  const rows = leases
    .map((l) => {
      let pidCount = 0;
      try {
        const arr = JSON.parse(l.tracked_pids_json || '[]');
        if (Array.isArray(arr)) pidCount = arr.length;
      } catch {
        pidCount = 0;
      }
      const chatRow = (latest.chats || []).find((c) => c.conv_id === l.conv_id);
      const isActiveLease = l.state === 'held' || l.state === 'reserved';
      const afterTag =
        !isActiveLease && chatRow?.wait_after_conv_id
          ? `<span class="tag">AFTER ${esc(chatLabelById(chatRow.wait_after_conv_id))}</span>`
          : '';
      const holdRemS = l.manual_hold_remaining_s || 0;
      const holdMins = holdRemS > 0 ? Math.max(1, Math.ceil(holdRemS / 60)) : 0;
      const startTimeoutS = l.start_use_timeout_s || 0;
      const startElapsedS = l.start_use_elapsed_s || 0;
      const unstartedTag =
        l.resource_id === 'pixel' &&
        l.state === 'held' &&
        !l.first_device_use_ms &&
        holdMins === 0 &&
        startTimeoutS > 0
          ? `<span class="tag verdict-drop" title="No adb/device command started yet">UNSTARTED ${startElapsedS}s/${startTimeoutS}s</span>`
          : '';
      const isPixelActive =
        l.resource_id === 'pixel' && (l.state === 'held' || l.state === 'reserved');
      const isPixelQueued =
        l.resource_id === 'pixel' && (l.state === 'queued' || l.state === 'preempted');
      const yieldRemS = l.yield_remaining_s || 0;
      const yieldingTag =
        isPixelActive && l.yielding_for_conv_id
          ? `<span class="tag verdict-drop" title="Gracefully handing off Pixel to promoted session">YIELDING -&gt; ${esc(l.yielding_for_title || l.yielding_for_conv_id.slice(0, 8))} (${yieldRemS}s)</span>`
          : '';
      const promotedTag =
        isPixelQueued && (l.priority || 0) > 0
          ? `<span class="tag verdict-ok">PROMOTED +${l.priority}</span>`
          : '';
      const holdControls = isPixelActive
        ? holdMins > 0
          ? `<button type="button" class="btn-secondary btn-compact" data-lease-hold="${esc(l.lease_id)}">+15m</button>
              <button type="button" class="btn-secondary btn-compact" data-lease-end-hold="${esc(l.lease_id)}">End Hold</button>`
          : `<button type="button" class="btn-secondary btn-compact" data-lease-hold="${esc(l.lease_id)}">+15m Hold</button>`
        : isPixelQueued
          ? `<button type="button" class="btn-accent btn-compact" data-lease-promote="${esc(l.lease_id)}" title="Move to front of Pixel queue and gracefully hand off current holder">Promote</button>`
          : '';
      return `
        <tr>
          <td data-label="Resource">
            <span class="chat-name mono">${esc(l.resource_id)}</span>
            <span class="chat-meta">
              <span>${esc(chatLabelById(l.conv_id))}</span>
              <span class="tag ${l.state === 'held' || l.state === 'reserved' ? 'verdict-ok' : ''}">${esc(l.state.toUpperCase())}</span>
              ${yieldingTag}
              ${promotedTag}
              ${holdMins > 0 ? `<span class="tag verdict-ok" title="${esc(l.manual_hold_reason || 'Manual human test hold')}">MANUAL HOLD ${holdMins}m</span>` : ''}
              ${unstartedTag}
              ${l.game_name ? `<span class="tag">${esc(l.game_name)}</span>` : ''}
              ${afterTag}
              ${pidCount ? `<span>${pidCount} PID${pidCount === 1 ? '' : 's'}</span>` : ''}
            </span>
          </td>
          <td data-label="Action" class="col-action">
            <div class="inline-actions">
              ${holdControls}
              <button type="button" class="btn-secondary btn-compact" data-lease-requeue="${esc(l.lease_id)}">Requeue</button>
              <button type="button" class="btn-danger-outline btn-compact" data-lease-revoke="${esc(l.lease_id)}">Revoke</button>
            </div>
          </td>
        </tr>
      `;
    })
    .join('');

  return `
    <section class="dispatch-card">
      <div class="band-header">
        <div class="band-title-wrap">
          <span class="band-count">${pad2(leases.length)}</span>
          <h2>Active Leases</h2>
        </div>
        <span class="band-sub">Hardware and landing locks</span>
      </div>
      <table class="data-table">
        <thead><tr><th>Lease</th><th class="col-action">Controls</th></tr></thead>
        <tbody>${rows}</tbody>
      </table>
    </section>
  `;
}

function renderIdleDirectory(idleChats: ChatRow[], exemptCount: number): string {
  const q = searchQuery.trim().toLowerCase();
  const filtered = idleChats.filter((c) => {
    if (!q) return true;
    return (
      (c.title || '').toLowerCase().includes(q) ||
      (c.user_note || '').toLowerCase().includes(q) ||
      (c.audit_verdict || '').toLowerCase().includes(q) ||
      (c.audit_summary || '').toLowerCase().includes(q) ||
      c.conv_id.toLowerCase().includes(q) ||
      c.mode.toLowerCase().includes(q)
    );
  });
  const pinnedIdle = filtered.filter((c) => Boolean(c.pinned));
  const unpinnedIdle = filtered.filter((c) => !c.pinned);
  const visible =
    showAllIdle || q
      ? [...pinnedIdle, ...unpinnedIdle]
      : [...pinnedIdle, ...unpinnedIdle.slice(0, IDLE_DEFAULT_LIMIT)];
  const hiddenCount = Math.max(0, filtered.length - visible.length);

  const body = visible.length
    ? `<table class="data-table">
        <thead><tr><th>Conversation</th><th class="col-pin">Pin</th><th class="col-note">Note</th><th class="col-action">Mode</th></tr></thead>
        <tbody>${visible
          .map(
            (c) => `
            <tr class="${c.pinned ? 'row-pinned' : ''}">
              <td data-label="Conversation">
                <span class="chat-name">${esc(c.title || c.conv_id.slice(0, 8))}</span>
                <span class="chat-meta">
                  ${renderVerdictTag(c)}
                  <span class="mono">${esc(formatAge(c))}</span>
                  <span class="mono">${esc(c.conv_id.slice(0, 8))}</span>
                </span>
                ${c.audit_summary ? `<div class="audit-line">${esc(c.audit_summary)}</div>` : ''}
              </td>
              <td data-label="Pin" class="col-pin">${renderPinButton(c)}</td>
              <td data-label="Note" class="col-note">${renderNoteInput(c)}</td>
              <td data-label="Mode" class="col-action">${renderModeWithDrop(c)}</td>
            </tr>`,
          )
          .join('')}</tbody>
      </table>`
    : `<div class="empty-box" style="border:none;border-radius:0;">${q ? `No idle chats match "${esc(searchQuery)}". Clear the filter to see all ${idleChats.length} chats.` : 'No idle chats discovered yet.'}</div>`;

  return `
    <section class="dispatch-card">
      <div class="band-header">
        <div class="band-title-wrap">
          <span class="band-count">${pad2(filtered.length)}</span>
          <h2>Idle Chats</h2>
        </div>
        <span class="band-sub">Unmanaged by default; zero wakeups until enrolled</span>
      </div>
      <div class="toolbar">
        <div class="search-wrap">
          <label for="idle-search" class="muted">Filter</label>
          <input id="idle-search" type="search" value="${esc(searchQuery)}" placeholder="Search chats by title..." />
        </div>
        <label class="checkbox-label">
          <input type="checkbox" id="chk-exempt" ${showExempt ? 'checked' : ''} />
          <span>Show Exempt (${exemptCount})</span>
        </label>
      </div>
      ${body}
      ${
        hiddenCount > 0 || (showAllIdle && unpinnedIdle.length > IDLE_DEFAULT_LIMIT && !q)
          ? `<div class="directory-footer">
              <span class="muted">Showing ${visible.length} of ${filtered.length} idle chats (${pinnedIdle.length} pinned + ${visible.length - pinnedIdle.length} recent)</span>
              <button type="button" id="btn-toggle-idle" class="btn-secondary btn-compact">
                ${showAllIdle ? `Show pinned + ${IDLE_DEFAULT_LIMIT} recent` : `Show all ${filtered.length}`}
              </button>
            </div>`
          : ''
      }
    </section>
  `;
}

function renderSessions(force = false): void {
  const el = document.getElementById('panel-sessions');
  if (!el) return;
  const activeEl = document.activeElement;
  if (
    !force &&
    activeEl &&
    el.contains(activeEl) &&
    (activeEl.tagName === 'SELECT' || activeEl.tagName === 'INPUT')
  ) {
    return;
  }

  const allChats = latest.chats || [];
  const exemptCount = allChats.filter((c) => c.mode === 'exempt').length;
  const chats = allChats.filter((c) => showExempt || c.mode !== 'exempt');
  const active = chats.filter((c) => isActiveChat(c));
  const waiting = chats.filter((c) => isWaitingChat(c));
  const idle = chats.filter((c) => !isActiveChat(c) && !isWaitingChat(c));
  const incidents = latest.incidents || [];
  const leases = latest.leases || [];

  el.innerHTML = `
    ${renderWaitingBand(waiting, incidents)}
    ${renderAuditBar(allChats)}
    <div class="ops-split">
      ${renderActiveCard(active)}
      ${renderLeasesCard(leases)}
    </div>
    ${renderIdleDirectory(idle, exemptCount)}
  `;

  document.getElementById('btn-audit-fast')?.addEventListener('click', async (ev) => {
    const btn = ev.currentTarget as HTMLButtonElement;
    btn.disabled = true;
    const res = await callTool('ctl_audit_chats', {
      scope: 'all',
      stale_hours: staleThresholdHours,
      deep: false,
    });
    if (res) {
      auditNotice = `Audited ${res.audited ?? 0} chats (0 tokens).`;
      auditNoticeIsError = false;
    }
    await refreshSnapshot(true);
  });

  document.getElementById('btn-audit-deep')?.addEventListener('click', async (ev) => {
    const btn = ev.currentTarget as HTMLButtonElement;
    btn.disabled = true;
    auditNotice = '';
    auditNoticeIsError = false;
    await callTool('ctl_audit_chats', {
      scope: 'all',
      stale_hours: staleThresholdHours,
      deep: true,
    });
    await refreshSnapshot(true);
  });

  document.getElementById('stale-hours-input')?.addEventListener('change', (ev) => {
    const raw = Number((ev.target as HTMLInputElement).value);
    if (Number.isFinite(raw) && raw >= 1 && raw <= 720) {
      staleThresholdHours = Math.round(raw);
      renderSessions(true);
    }
  });

  document.getElementById('btn-bulk-demote')?.addEventListener('click', async (ev) => {
    const btn = ev.currentTarget as HTMLButtonElement;
    btn.disabled = true;
    const res = await callTool('ctl_bulk_demote_stale', {
      older_than_hours: staleThresholdHours,
    });
    if (res) {
      const demoted = Array.isArray(res.demoted) ? res.demoted.length : 0;
      const pinnedSkipped = res.skipped_pinned ?? 0;
      const leaseSkipped = res.skipped_active_lease ?? 0;
      const parts = [`Demoted ${demoted} stale chat${demoted === 1 ? '' : 's'} (> ${staleThresholdHours}h)`];
      if (pinnedSkipped > 0) parts.push(`protected ${pinnedSkipped} pinned`);
      if (leaseSkipped > 0) parts.push(`kept ${leaseSkipped} holding a lease`);
      auditNotice = `${parts.join('; ')}.`;
      auditNoticeIsError = false;
    }
    await refreshSnapshot(true);
  });

  document.getElementById('idle-search')?.addEventListener('input', (ev) => {
    searchQuery = (ev.target as HTMLInputElement).value;
    renderSessions(true);
    const nextInput = document.getElementById('idle-search') as HTMLInputElement | null;
    if (nextInput) {
      nextInput.focus();
      nextInput.setSelectionRange(searchQuery.length, searchQuery.length);
    }
  });
  document.getElementById('chk-exempt')?.addEventListener('change', (ev) => {
    showExempt = (ev.target as HTMLInputElement).checked;
    renderSessions(true);
  });
  document.getElementById('btn-toggle-idle')?.addEventListener('click', () => {
    showAllIdle = !showAllIdle;
    renderSessions(true);
  });
  el.querySelectorAll<HTMLSelectElement>('select[data-mode-conv]').forEach((sel) => {
    sel.addEventListener('change', async () => {
      sel.disabled = true;
      await callTool('ctl_set_chat_mode', { conv_id: sel.dataset.modeConv, mode: sel.value });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-drop-conv]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      await callTool('ctl_set_chat_mode', { conv_id: btn.dataset.dropConv, mode: 'unmanaged' });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-unblock-conv]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      await callTool('ctl_set_chat_defer', { conv_id: btn.dataset.unblockConv, after_conv_id: '' });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-pin-conv]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      const nextPinned = btn.dataset.pinNext === '1';
      await callTool('ctl_set_chat_meta', { conv_id: btn.dataset.pinConv, pinned: nextPinned });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLInputElement>('input[data-note-conv]').forEach((inp) => {
    const saveNote = async (): Promise<void> => {
      const nextVal = inp.value.trim();
      const orig = inp.dataset.noteOrig || '';
      if (nextVal === orig) return;
      inp.disabled = true;
      const res = await callTool('ctl_set_chat_meta', {
        conv_id: inp.dataset.noteConv,
        user_note: nextVal,
      });
      if (res) {
        inp.dataset.noteOrig = nextVal;
        auditNotice = nextVal ? 'Saved chat note.' : 'Cleared chat note.';
        auditNoticeIsError = false;
      }
      await refreshSnapshot(true);
    };
    inp.addEventListener('keydown', (ev) => {
      if (ev.key === 'Enter') {
        ev.preventDefault();
        void saveNote();
      } else if (ev.key === 'Escape') {
        inp.value = inp.dataset.noteOrig || '';
        inp.blur();
      }
    });
    inp.addEventListener('blur', () => {
      void saveNote();
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-dismiss-inc]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      await callTool('ctl_dismiss_incident', { incident_id: Number(btn.dataset.dismissInc) });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-lease-promote]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      await callTool('ctl_lease_action', { lease_id: btn.dataset.leasePromote, action: 'promote' });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-lease-hold]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      await callTool('ctl_lease_action', { lease_id: btn.dataset.leaseHold, action: 'hold_human' });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-lease-end-hold]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      await callTool('ctl_lease_action', { lease_id: btn.dataset.leaseEndHold, action: 'end_hold' });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-lease-requeue]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      await callTool('ctl_lease_action', { lease_id: btn.dataset.leaseRequeue, action: 'requeue' });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-lease-revoke]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      await callTool('ctl_lease_action', { lease_id: btn.dataset.leaseRevoke, action: 'revoke' });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-copy-cmd]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      const cmd = btn.dataset.copyCmd || '';
      if (cmd && navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(cmd).catch(() => {});
        btn.textContent = 'Copied';
      }
    });
  });
}

function renderRules(): void {
  const el = document.getElementById('rules-dynamic');
  if (!el) return;
  const rules = latest.rules || [];
  const mutable = rules.filter((r) => !r.locked);
  const locked = rules.filter((r) => Boolean(r.locked));
  const hasPreset = mutable.some((r) => r.preset_pack === 'winlator-egm');

  const mutableBody = mutable.length
    ? `<table class="data-table">
        <thead><tr><th>Rule</th><th>Policy</th><th>Enabled</th><th></th></tr></thead>
        <tbody>${mutable
          .map(
            (r) => `
            <tr>
              <td data-label="Rule">
                <span class="chat-name">${esc(r.name)}</span>
                <span class="chat-meta">
                  <span class="tag">${esc(r.enforcement.toUpperCase())}</span>
                  <span class="mono">${esc(r.scope)}</span>
                </span>
              </td>
              <td data-label="Policy">${esc(r.enforcement === 'hook' ? summarizeHookRule(r) : r.prompt_text)}</td>
              <td data-label="Enabled">
                <input type="checkbox" aria-label="Toggle ${esc(r.name)}" data-rule-toggle="${esc(r.rule_id)}" ${r.enabled ? 'checked' : ''} />
              </td>
              <td data-label="Remove">
                <button type="button" class="btn-secondary btn-compact" data-rule-del="${esc(r.rule_id)}">Remove</button>
              </td>
            </tr>`,
          )
          .join('')}</tbody>
      </table>`
    : `<div class="empty-box" style="border:none;border-radius:0;">No custom rules configured yet. Load the Winlator/EGM preset above or expand "Add or Update Rule" below.</div>`;

  const lockedBody = locked
    .map(
      (r) => `
      <tr>
        <td data-label="Safety Rule">
          <span class="chat-name">${esc(r.name)}</span>
          <span class="chat-meta"><span class="tag locked">LOCKED ${esc(r.enforcement.toUpperCase())}</span></span>
        </td>
        <td data-label="Invariant">${esc(r.enforcement === 'hook' ? summarizeHookRule(r) : r.prompt_text)}</td>
      </tr>`,
    )
    .join('');

  el.innerHTML = `
    <div class="preset-strip">
      <div class="preset-copy">
        <strong>Winlator &amp; EGM Rule Pack</strong>
        <span class="muted">${hasPreset ? 'Loaded into Rules Table. Toggle any row below or reload defaults.' : 'Adds Winlator idle-kill, 40 C -> 33 C thermal recovery, Gradle and branch locks, and Auto-AP policies.'}</span>
      </div>
      <button type="button" id="btn-load-winlator" class="${hasPreset ? 'btn-secondary' : 'btn-accent'}">
        ${hasPreset ? 'Reload winlator-egm Preset' : 'Load winlator-egm Preset'}
      </button>
    </div>

    <section class="dispatch-card">
      <div class="band-header">
        <div class="band-title-wrap">
          <span class="band-count">${pad2(mutable.length)}</span>
          <h2>Active Rules</h2>
        </div>
        <span class="band-sub">Hook rules take 0 prompt tokens; prompt rules inject on enrolled turn start</span>
      </div>
      ${mutableBody}
    </section>

    <section class="dispatch-card">
      <div class="band-header">
        <div class="band-title-wrap">
          <span class="band-count">${pad2(locked.length)}</span>
          <h2>Locked Safety Floor</h2>
        </div>
        <span class="band-sub">Immutable guardrails enforced by the daemon</span>
      </div>
      <table class="data-table">
        <thead><tr><th>Guardrail</th><th>Enforcement</th></tr></thead>
        <tbody>${lockedBody}</tbody>
      </table>
    </section>
  `;

  document.getElementById('btn-load-winlator')?.addEventListener('click', async (ev) => {
    const btn = ev.currentTarget as HTMLButtonElement;
    btn.disabled = true;
    await callTool('ctl_load_preset', { preset_name: 'winlator-egm' });
    await refreshSnapshot(true);
  });
  el.querySelectorAll<HTMLInputElement>('input[data-rule-toggle]').forEach((chk) => {
    chk.addEventListener('change', async () => {
      chk.disabled = true;
      await callTool('ctl_rule_toggle', { rule_id: chk.dataset.ruleToggle, enabled: chk.checked });
      await refreshSnapshot(true);
    });
  });
  el.querySelectorAll<HTMLButtonElement>('button[data-rule-del]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      await callTool('ctl_rule_delete', { rule_id: btn.dataset.ruleDel });
      await refreshSnapshot(true);
    });
  });
}

function renderReceipts(): void {
  const el = document.getElementById('panel-receipts');
  if (!el) return;
  const receipts = latest.receipts || [];
  const audit = latest.audit || [];

  const rcptContent = receipts.length
    ? `<div class="receipt-grid">${receipts
        .map(
          (r) => `
          <article class="receipt-item">
            <div class="receipt-head">
              <span class="chat-name">${esc(chatLabelById(r.conv_id))}</span>
              <span class="tag ${r.status === 'adopted' ? 'verdict-ok' : 'verdict-drop'}">${esc(r.status.toUpperCase())}</span>
            </div>
            <div><strong>${esc(r.decision_summary)}</strong></div>
            <div class="muted">${esc(r.tradeoff_summary)}</div>
            ${r.target_ref ? `<div class="mono muted">${esc(r.target_ref)}</div>` : ''}
            ${
              r.status === 'adopted'
                ? `<button type="button" class="btn-danger-outline btn-compact" data-veto="${esc(r.receipt_id)}">Veto &amp; Re-open</button>`
                : '<span class="muted">Vetoed and queued for re-review</span>'
            }
          </article>`,
        )
        .join('')}</div>`
    : '<div class="empty-box" style="border:none;border-radius:0;">No Auto-AP receipts recorded yet. Receipts appear here when an Autopilot chat adopts an internal consensus.</div>';

  const auditRows = audit.length
    ? `<table class="data-table">
        <thead><tr><th>Time</th><th>Event</th><th>Chat</th><th>Details</th></tr></thead>
        <tbody>${audit
          .map(
            (a) => `
            <tr>
              <td data-label="Time" class="mono">${esc(formatLocalTime(a.ts_ms))}</td>
              <td data-label="Event" class="mono">${esc(a.event)}</td>
              <td data-label="Chat">${a.conv_id ? esc(chatLabelById(a.conv_id)) : '<span class="muted">daemon</span>'}</td>
              <td data-label="Details" class="mono muted">${esc(a.detail_json)}</td>
            </tr>`,
          )
          .join('')}</tbody>
      </table>`
    : '<div class="empty-box" style="border:none;border-radius:0;">No daemon events recorded yet.</div>';

  el.innerHTML = `
    <section class="dispatch-card">
      <div class="band-header">
        <div class="band-title-wrap">
          <span class="band-count">${pad2(receipts.length)}</span>
          <h2>Auto-AP Veto Receipts</h2>
        </div>
        <span class="band-sub">2-line consensus summaries with 1-click re-open</span>
      </div>
      ${rcptContent}
    </section>

    <section class="dispatch-card">
      <div class="band-header">
        <div class="band-title-wrap">
          <span class="band-count">${pad2(audit.length)}</span>
          <h2>Recent Audit Log</h2>
        </div>
        <span class="band-sub">Latest 40 lease, hook, and daemon transitions</span>
      </div>
      ${auditRows}
    </section>
  `;

  el.querySelectorAll<HTMLButtonElement>('button[data-veto]').forEach((btn) => {
    btn.addEventListener('click', async () => {
      btn.disabled = true;
      await callTool('ctl_veto_receipt', { receipt_id: btn.dataset.veto });
      await refreshSnapshot(true);
    });
  });
}

function render(force = false): void {
  if (!hasLoadedOnce) return;
  updateTabCounts();
  renderDeviceStrip();
  renderSessions(force);
  renderRules();
  renderReceipts();
}

function switchTab(nextTab: string): void {
  currentTab = nextTab;
  const tabs = Array.from(document.querySelectorAll<HTMLButtonElement>('[role="tab"]'));
  for (const btn of tabs) {
    const active = btn.dataset.tab === currentTab;
    btn.classList.toggle('active', active);
    btn.setAttribute('aria-selected', String(active));
    btn.tabIndex = active ? 0 : -1;
  }
  for (const name of ['sessions', 'rules', 'receipts']) {
    const panel = document.getElementById(`panel-${name}`);
    if (!panel) continue;
    const hidden = name !== currentTab;
    panel.classList.toggle('hidden', hidden);
    panel.hidden = hidden;
  }
}

function wireStaticControls(): void {
  const tabs = Array.from(document.querySelectorAll<HTMLButtonElement>('[role="tab"]'));
  tabs.forEach((btn, idx) => {
    btn.addEventListener('click', () => switchTab(btn.dataset.tab || 'sessions'));
    btn.addEventListener('keydown', (ev) => {
      if (ev.key !== 'ArrowRight' && ev.key !== 'ArrowLeft' && ev.key !== 'Home' && ev.key !== 'End') {
        return;
      }
      ev.preventDefault();
      const targetIdx =
        ev.key === 'Home'
          ? 0
          : ev.key === 'End'
            ? tabs.length - 1
            : (idx + (ev.key === 'ArrowRight' ? 1 : tabs.length - 1)) % tabs.length;
      const next = tabs[targetIdx];
      next.focus();
      switchTab(next.dataset.tab || 'sessions');
    });
  });

  document.getElementById('btn-retry')?.addEventListener('click', () => {
    void refreshSnapshot(true, true);
  });

  document.getElementById('btn-refresh')?.addEventListener('click', async (ev) => {
    const btn = ev.currentTarget as HTMLButtonElement;
    btn.disabled = true;
    btn.textContent = 'Refreshing...';
    try {
      await refreshSnapshot(true, true);
    } finally {
      btn.disabled = false;
      btn.textContent = 'Refresh';
    }
  });

  const enfSel = document.getElementById('f-enforcement') as HTMLSelectElement | null;
  const tplField = document.getElementById('field-template');
  const bodyLabel = document.getElementById('label-body');
  const bodyArea = document.getElementById('f-body') as HTMLTextAreaElement | null;
  const syncFormMode = (): void => {
    const isHook = enfSel?.value === 'hook';
    tplField?.classList.toggle('hidden', !isHook);
    if (bodyLabel) {
      bodyLabel.textContent = isHook
        ? 'Hook Parameters (JSON object)'
        : 'Prompt Policy (max 400 characters)';
    }
    if (bodyArea) {
      bodyArea.placeholder = isHook
        ? '{"grant_below_c": 33.0, "warn_above_c": 40.0}'
        : 'Plain-English instruction injected into enrolled chats.';
    }
  };
  enfSel?.addEventListener('change', syncFormMode);
  syncFormMode();

  const form = document.getElementById('rule-form') as HTMLFormElement | null;
  const feedback = document.getElementById('rule-form-feedback');
  form?.addEventListener('submit', async (ev) => {
    ev.preventDefault();
    const fd = new FormData(form);
    const ruleId = String(fd.get('rule_id') || '').trim();
    const name = String(fd.get('name') || '').trim();
    const enforcement = String(fd.get('enforcement') || 'prompt');
    const body = String(fd.get('body') || '').trim();
    if (!ruleId || !name) {
      if (feedback) {
        feedback.textContent = 'Enter both a Rule ID and a Display Name.';
        feedback.classList.add('error');
      }
      return;
    }
    const rule: Record<string, unknown> = {
      rule_id: ruleId,
      name,
      enforcement,
      category: String(fd.get('category') || 'autopilot'),
      scope: String(fd.get('scope') || 'global').trim() || 'global',
      enabled: true,
    };
    if (enforcement === 'hook') {
      rule.template_type = String(fd.get('template_type') || 'resource_lease');
      rule.params_json = body || '{}';
    } else {
      rule.prompt_text = body;
    }
    const res = await callTool('ctl_rule_upsert', { rule });
    if (res && feedback) {
      feedback.textContent = `Saved rule "${name}".`;
      feedback.classList.remove('error');
      form.reset();
      syncFormMode();
      await refreshSnapshot(true);
    } else if (feedback) {
      feedback.textContent = 'Rule rejected by daemon. Check ID or JSON params.';
      feedback.classList.add('error');
    }
  });
}

function applyThemeContext(
  _ctx: { theme?: string; styles?: { variables?: Record<string, string | undefined> } } | undefined,
): void {
  // Always lock to dark Waybar/Hyprland cobalt-cyan theme (user never uses light mode).
  document.documentElement.setAttribute('data-theme', 'dark');
  applyDocumentTheme('dark');
}

app.ontoolresult = (result) => {
  const sc = decodeResult(
    result as { structuredContent?: unknown; content?: Array<{ type?: string; text?: string }> },
  );
  if (sc.device || sc.chats || sc.rules) {
    applySnapshot(sc, true);
  }
};

app.onhostcontextchanged = (ctx) => {
  applyThemeContext(ctx);
};

async function boot(): Promise<void> {
  wireStaticControls();
  try {
    await app.connect();
    applyThemeContext(app.getHostContext());
    await refreshSnapshot(true);
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    setBanner(`Host bridge failed to connect: ${msg}`);
    setConnState('Offline');
  }
  window.setInterval(() => {
    void refreshSnapshot(false);
  }, 2000);
}

void boot();
