import { invoke } from '@tauri-apps/api/core'
import type { PreviewState } from './data'

export type AppInfo = {
  version: string
  platform: string
  arch: string
  database: string
  runtime: string
}

export type SystemRuleCategory = 'allow' | 'block' | 'translation' | 'anchor' | 'other'
export type SystemRule = {
  id: string
  sourceId: string
  name: string
  category: SystemRuleCategory
  direction: 'in' | 'out' | 'both' | 'unknown'
  protocols: string
  ports: string
  remotePorts: string
  source: string
  destination: string
  application: string
  enabled: boolean | null
  raw: string
}
export type SystemRuleSource = {
  id: string
  label: string
  kind: 'config' | 'live' | 'system'
  status: 'ok' | 'permission' | 'error' | 'unsupported'
  message: string
  ruleCount: number
}
export type SystemRuleInventory = {
  platform: string
  readAt: number
  sources: SystemRuleSource[]
  rules: SystemRule[]
}

/** True when the page is running inside the Tauri WebView rather than a browser. */
export function isDesktop(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window
}

/** Same Rust/SQLite backend through IPC in Tauri, loopback HTTP in a browser. */
async function call<T>(command: string, args: Record<string, unknown> = {}): Promise<T> {
  if (isDesktop()) return invoke<T>(command, args)
  const timeout = ['read_system_rules', 'apply_rules', 'install_service', 'uninstall_service'].includes(command)
    ? 120000
    : command === 'service_overview' || command === 'plan_apply_rules'
      ? 30000
      : 15000
  const response = await fetch(`/api/${command}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(args),
    signal: AbortSignal.timeout(timeout),
  })
  const result = await response.json()
  if (!response.ok || !result.ok) throw new Error(result.error ?? `HTTP ${response.status}`)
  return result.data as T
}

/**
 * Load the persisted state from the Rust-side SQLite store. Returns `null` when
 * the store is still empty, so the caller displays an empty configuration.
 */
export async function loadDesktopState(): Promise<PreviewState | null> {
  return call<PreviewState | null>('load_state')
}

/** Persist the whole preview state. Rust re-validates every rule before writing. */
export async function saveDesktopState(state: PreviewState): Promise<void> {
  await call('save_state', { payload: state })
}

export async function resetDesktopState(): Promise<void> {
  await call('reset_state')
}

/** Render the isolated PF anchor body from the shared Rust policy core. */
export async function renderPolicy(state: PreviewState): Promise<string> {
  return call<string>('preview_policy', { payload: state })
}

export async function readAppInfo(): Promise<AppInfo | null> {
  return call<AppInfo>('app_info')
}

/** Automatically choose the reader on the host, including in browser mode. */
export async function readSystemRules(): Promise<SystemRuleInventory> {
  return call<SystemRuleInventory>('read_system_rules')
}

export type LogSnapshot = {
  status: 'connected' | 'missing_interface' | 'permission' | 'error' | 'unsupported'
  message: string
  interface: string | null
  interfaces: string[]
  checkedAt: number
  undecodable: number
  kernelDropped: number | null
  events: {
    id: string; timestampMs: number; source: string; local: string; port: number;
    sourcePort: number; destinationPort: number; protocol: 'tcp' | 'udp'; result: 'allow' | 'block';
    direction: 'in' | 'out'; ruleLabel: string;
  }[]
}

export async function readAccessLogs(): Promise<LogSnapshot> {
  return call<LogSnapshot>('read_access_logs')
}

export type ServiceCapabilities = {
  protocol: number
  platform: string
  serviceVersion: string
  collector: string
  observesAllInbound: boolean
  canRemoveExistingState: boolean
  allowEventsReliable: boolean
}

export type ServiceStatus = {
  capabilities: ServiceCapabilities
  collectorState: string
  collectorMessage: string
  policyVersion: string | null
  policyMounted: boolean
  lastEventMs: number | null
  lastHeartbeatMs: number
  startedMs: number
  eventsToday: number
  droppedEvents: number
  undecodableEvents: number
  lateEvents: number
  openGaps: number
  databaseBytes: number
  retention: { days: number; maxDbBytes: number }
  scan: Record<string, number>
  trustedUsers: string[]
}

export type ServiceDiagnostic = {
  id: string
  label: string
  status: 'ok' | 'warn' | 'error' | 'unsupported'
  message: string
  remedy: string | null
}

export type ServiceOverview = {
  available: boolean
  socket: string
  platform: string
  status: ServiceStatus | null
  diagnostics: ServiceDiagnostic[] | null
  error: string | null
  serviceBinary: string | null
  installSupported: boolean
}

export type ApplyPlan = {
  token: string
  policyVersion: string
  warnings: string[]
  diff: string[]
  stateClearPorts: number[]
}

export type PortStateOutcome = {
  port: number
  removed: number
  status: string
  detail: string
}

export type ApplyResult = {
  policyVersion: string
  appliedMs: number
  mounted: boolean
  warnings: string[]
  stateClear: PortStateOutcome[]
}

export type ServiceEventRow = {
  bucketMs: number
  sourceIp: string
  localIp: string
  localPort: number
  protocol: 'tcp' | 'udp'
  action: 'allow' | 'block'
  direction: 'in' | 'out'
  ruleId: string
  ruleLabel: string
  policyVersion: string
  origin: string
  firstMs: number
  lastMs: number
  count: number
  sampleSourcePort: number
  iface: string
  truncated: boolean
}

export type QueryEventsResult = {
  rows: ServiceEventRow[]
  nextCursor: string | null
  summary: { total: number; blocked: number; sources: number; ports: number }
}

export type ServiceEventsParams = {
  fromMs?: number
  toMs?: number
  sourceIp?: string
  localPort?: number
  protocol?: 'tcp' | 'udp'
  action?: 'allow' | 'block'
  direction?: 'in' | 'out'
  limit?: number
  cursor?: string
}

export type ServiceAlertRow = {
  id: string
  sourceIp: string
  kind: 'port_scan' | 'sequential_scan' | 'block_flood' | 'probe'
  severity: 'info' | 'warn' | 'critical'
  firstMs: number
  lastMs: number
  windowMs: number
  distinctPorts: number
  eventCount: number
  blockedCount: number
  evidence: { ports: number[]; protocols: string[]; rules: string[]; windowMs: number; truncated: boolean }
  occurrences: number
  ackedMs: number | null
}

export type QueryAlertsResult = {
  rows: ServiceAlertRow[]
  unacked: number
}

export async function readServiceOverview(): Promise<ServiceOverview> {
  return call<ServiceOverview>('service_overview')
}

export async function planApplyRules(state: PreviewState): Promise<ApplyPlan> {
  return call<ApplyPlan>('plan_apply_rules', { payload: state })
}

export async function applyRules(state: PreviewState, confirmToken: string): Promise<ApplyResult> {
  return call<ApplyResult>('apply_rules', { payload: state, confirmToken })
}

export async function clearRules(): Promise<number> {
  const result = await call<{ cleared: number }>('clear_rules')
  return result.cleared
}

export async function queryServiceEvents(params: ServiceEventsParams): Promise<QueryEventsResult> {
  return call<QueryEventsResult>('query_service_events', { params })
}

export async function queryServiceAlerts(params: {
  sinceMs?: number
  includeAcked?: boolean
  severity?: 'info' | 'warn' | 'critical'
  limit?: number
}): Promise<QueryAlertsResult> {
  return call<QueryAlertsResult>('query_service_alerts', { params })
}

export async function ackServiceAlerts(ids: string[]): Promise<number> {
  const result = await call<{ acked: number }>('ack_service_alerts', { ids })
  return result.acked
}

export async function installService(): Promise<string> {
  const result = await call<{ message: string }>('install_service')
  return result.message
}

export async function uninstallService(): Promise<string> {
  const result = await call<{ message: string }>('uninstall_service')
  return result.message
}

/** Sends a system notification (macOS Notification Center); failures are non-fatal. */
export async function sendNotification(title: string, body: string): Promise<void> {
  try {
    await call('send_notification', { title, body })
  } catch {
    // The in-app toast already surfaced the event; never fail the UI over a
    // notification permission or an unsupported platform.
  }
}
