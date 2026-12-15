import { useQuery } from '@tanstack/react-query'
import { ackServiceAlerts, queryServiceAlerts, queryServiceEvents, readAccessLogs } from '../bridge'
import type { LogSnapshot, ServiceAlertRow } from '../bridge'
import { formatTime } from '../data'
import type { AccessEvent } from '../data'
import { useServiceOverview } from './use-service'

const labels = { connected: 'PF 日志已读取', missing_interface: '缺少 PFLOG 接口', permission: '需要日志读取权限', error: '日志读取失败', unsupported: '该平台日志待接入' }
const collectorLabels: Record<string, string> = {
  running: '后台服务持续采集中',
  starting: '采集启动中',
  degraded: '采集降级',
  stopped: '采集未运行',
}

/**
 * Access log source. When the background service is reachable, events come
 * from its continuous SQLite-backed collector (aggregated rows, scan alerts);
 * otherwise the legacy bounded PFLOG reader remains as a clearly labelled
 * fallback.
 */
export function useAccessLogs(enabled = true) {
  const overview = useServiceOverview(enabled)
  const serviceAvailable = overview.data?.available === true
  const overviewReady = overview.isSuccess || overview.isError
  const legacy = useQuery({
    queryKey: ['access-logs'], queryFn: readAccessLogs,
    enabled: enabled && overviewReady && !serviceAvailable,
    retry: false,
    refetchOnWindowFocus: false,
    refetchInterval: query => query.state.data?.status === 'connected' ? 1500 : false,
  })
  const serviceEvents = useQuery({
    queryKey: ['service-events'],
    queryFn: () => queryServiceEvents({ limit: 500 }),
    enabled: enabled && serviceAvailable,
    retry: false,
    refetchOnWindowFocus: false,
    refetchInterval: 2000,
  })
  const serviceAlerts = useQuery({
    queryKey: ['service-alerts'],
    queryFn: () => queryServiceAlerts({ limit: 50 }),
    enabled: enabled && serviceAvailable,
    retry: false,
    refetchOnWindowFocus: false,
    refetchInterval: 5000,
  })

  const status = overview.data?.status ?? null
  const serviceEventsMapped: AccessEvent[] = (serviceEvents.data?.rows ?? []).map(row => ({
    id: `${row.lastMs}:${row.sourceIp}:${row.localPort}:${row.protocol}:${row.action}:${row.direction}:${row.ruleId}`,
    time: formatTime(new Date(row.lastMs)),
    source: row.sourceIp === '_other' ? '其他来源' : row.sourceIp,
    port: row.localPort,
    protocol: row.protocol,
    result: row.action,
    count: row.count,
    direction: row.direction,
    local: row.localIp,
    ruleLabel: row.ruleLabel,
    sourcePort: row.sampleSourcePort,
    destinationPort: row.localPort,
  }))
  const legacyEvents: AccessEvent[] = (legacy.data?.events ?? []).map(record => ({
    ...record, time: formatTime(new Date(record.timestampMs)), count: 1,
  }))
  const events = serviceAvailable ? serviceEventsMapped : legacyEvents

  const serviceData: LogSnapshot | undefined = serviceAvailable && status ? {
    status: status.collectorState === 'running' ? 'connected' : status.collectorState === 'degraded' ? 'unsupported' : 'error',
    message: `后台服务持续采集：${status.collectorMessage}`,
    interface: status.capabilities.collector,
    interfaces: [],
    checkedAt: Date.now(),
    undecodable: status.undecodableEvents,
    kernelDropped: status.droppedEvents,
    events: [],
  } : undefined
  const active = serviceAvailable ? serviceEvents : legacy
  const statusLabel = serviceAvailable
    ? status
      ? collectorLabels[status.collectorState] ?? `采集状态 ${status.collectorState}`
      : '后台服务已连接'
    : active.isError
      ? '日志后端连接失败'
      : legacy.data
        ? labels[legacy.data.status]
        : '正在检查日志源'

  return {
    ...legacy,
    data: serviceAvailable ? serviceData : legacy.data,
    isError: active.isError,
    error: active.error,
    isFetching: active.isFetching,
    refetch: active.refetch,
    events,
    statusLabel,
    mode: serviceAvailable ? ('service' as const) : ('legacy' as const),
    serviceAvailable,
    serviceStatus: status,
    serviceSummary: serviceAvailable ? serviceEvents.data?.summary ?? null : null,
    serviceMessage: status?.collectorMessage ?? overview.data?.error ?? null,
    alerts: (serviceAlerts.data?.rows ?? []) as ServiceAlertRow[],
    unackedAlerts: serviceAlerts.data?.unacked ?? 0,
    alertsFetching: serviceAlerts.isFetching,
    ackAlerts: async (ids: string[]) => {
      await ackServiceAlerts(ids)
      await serviceAlerts.refetch()
    },
  }
}
