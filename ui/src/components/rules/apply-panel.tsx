import { useQueryClient } from '@tanstack/react-query'
import {
  CheckCircle2,
  CircleAlert,
  Loader2,
  RefreshCw,
  ShieldCheck,
  ShieldOff,
  Wrench,
} from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import {
  applyRules,
  clearRules,
  installService,
  planApplyRules,
  uninstallService,
} from '../../bridge'
import type { ApplyPlan, ApplyResult } from '../../bridge'
import { useServiceOverview } from '../../hooks/use-service'
import { useAppStore } from '../../store/app-store'
import { ConfirmDialog } from '../feedback/confirm-dialog'
import { Button } from '../ui/button'
import { Card } from '../ui/card'

/**
 * Applies the saved rule configuration to the system firewall through the
 * privileged background service, or explains exactly why that is not possible.
 */
export function ApplyPanel() {
  const queryClient = useQueryClient()
  const overview = useServiceOverview()
  const rules = useAppStore(state => state.rules)
  const recordOperation = useAppStore(state => state.recordOperation)
  const [plan, setPlan] = useState<ApplyPlan | null>(null)
  const [result, setResult] = useState<ApplyResult | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [planning, setPlanning] = useState(false)
  const [applying, setApplying] = useState(false)
  const [clearing, setClearing] = useState(false)
  const [installing, setInstalling] = useState(false)
  const [clearDialogOpen, setClearDialogOpen] = useState(false)
  const [confirmUninstall, setConfirmUninstall] = useState(false)

  const available = overview.data?.available === true
  const status = overview.data?.status ?? null
  const mounted = available && status?.policyMounted === true
  const enabledCount = rules.filter(rule => rule.enabled).length

  function invalidate() {
    void queryClient.invalidateQueries({ queryKey: ['service-overview'] })
    void queryClient.invalidateQueries({ queryKey: ['service-events'] })
    void queryClient.invalidateQueries({ queryKey: ['service-alerts'] })
  }

  function snapshot() {
    const state = useAppStore.getState()
    return {
      rules: state.rules,
      operations: state.operations,
      preferences: state.preferences,
    }
  }

  async function requestPlan() {
    setError(null)
    setResult(null)
    setPlanning(true)
    try {
      setPlan(await planApplyRules(snapshot()))
    } catch (cause) {
      setPlan(null)
      setError(String(cause))
      recordOperation('预览规则应用', String(cause), undefined, '失败')
    } finally {
      setPlanning(false)
    }
  }

  async function confirmApply() {
    if (!plan) return
    setApplying(true)
    setError(null)
    try {
      const applied = await applyRules(snapshot(), plan.token)
      setResult(applied)
      setPlan(null)
      recordOperation(
        '应用规则到系统防火墙',
        `版本 ${applied.policyVersion} · ${applied.mounted ? '已挂载' : '未确认挂载'}${applied.warnings.length ? ` · ${applied.warnings.length} 条警告` : ''}`,
        undefined,
        applied.mounted ? '成功' : '失败',
      )
      toast.success(
        applied.mounted
          ? `规则已应用到系统防火墙（版本 ${applied.policyVersion}）`
          : '服务未确认规则挂载，请查看诊断信息',
      )
      invalidate()
    } catch (cause) {
      setError(String(cause))
      recordOperation('应用规则到系统防火墙', String(cause), undefined, '失败')
      toast.error(`应用规则失败：${String(cause)}`)
    } finally {
      setApplying(false)
    }
  }

  async function confirmClear() {
    setClearing(true)
    setError(null)
    try {
      const cleared = await clearRules()
      setClearDialogOpen(false)
      setPlan(null)
      setResult(null)
      recordOperation('撤销系统规则', `清除 ${cleared} 条本软件规则`)
      toast.success(`已撤销系统防火墙规则（${cleared} 条）`)
      invalidate()
    } catch (cause) {
      setError(String(cause))
      recordOperation('撤销系统规则', String(cause), undefined, '失败')
      toast.error(`撤销系统规则失败：${String(cause)}`)
    } finally {
      setClearing(false)
    }
  }

  async function install() {
    setInstalling(true)
    setError(null)
    try {
      const message = await installService()
      toast.success(message || '后台服务已安装并启动')
      invalidate()
    } catch (cause) {
      setError(String(cause))
      toast.error(`安装后台服务失败：${String(cause)}`)
    } finally {
      setInstalling(false)
    }
  }

  async function uninstall() {
    setInstalling(true)
    setError(null)
    try {
      const message = await uninstallService()
      setConfirmUninstall(false)
      toast.success(message || '后台服务已移除')
      invalidate()
    } catch (cause) {
      setError(String(cause))
      toast.error(`卸载后台服务失败：${String(cause)}`)
    } finally {
      setInstalling(false)
    }
  }

  const diagnostics = overview.data?.diagnostics ?? []
  const platform = overview.data?.platform ?? ''

  return (
    <Card className="mb-6">
      <div className="flex flex-col gap-3 border-b-2 border-ink bg-slab px-4 py-3.5 sm:flex-row sm:items-center sm:justify-between">
        <div className="flex min-w-0 items-center gap-3">
          <span className="grid size-9 shrink-0 place-items-center border-2 border-ink bg-paper">
            <ShieldCheck className="size-4" strokeWidth={2.6} />
          </span>
          <div className="min-w-0">
            <strong className="block font-mono text-[12px] font-bold">系统防火墙执行</strong>
            <span className="mt-0.5 block font-mono text-[11px]">
              {overview.isPending
                ? '正在检查后台服务…'
                : mounted
                  ? `已挂载版本 ${status?.policyVersion ?? '—'} · ${status?.capabilities.collector ?? ''} 采集 ${status?.collectorState ?? ''}`
                  : available
                    ? '后台服务已连接，当前规则尚未写入系统防火墙'
                    : '后台服务未运行'}
            </span>
          </div>
        </div>
        <span
          className={`inline-flex shrink-0 items-center gap-1.5 border-2 border-ink px-2 py-0.5 font-mono text-[11px] font-bold ${
            mounted ? 'bg-acid-lime' : available ? 'bg-tangerine' : 'bg-slab'
          }`}
        >
          <span className="size-1.5 border border-current bg-ink" />
          {mounted ? '规则已生效' : available ? '已连接' : '未连接'}
        </span>
      </div>

      <div className="space-y-3 px-4 py-4">
        {!available && !overview.isPending && (
          <div className="space-y-3">
            <p className="flex items-start gap-2 font-mono text-[12px] leading-[1.7]">
              <CircleAlert className="mt-0.5 size-4 shrink-0 text-hot-pink" strokeWidth={2.6} />
              <span>
                {overview.data?.error ?? overview.error?.message ?? '后台服务未运行'}
                {overview.data?.socket ? `（端点：${overview.data.socket}）` : ''}
              </span>
            </p>
            {overview.data?.installSupported ? (
              <div className="flex flex-wrap items-center gap-3">
                <Button size="sm" onClick={() => void install()} disabled={installing}>
                  {installing ? <Loader2 className="size-3.5 animate-spin" /> : <Wrench className="size-3.5" />}
                  {installing ? '正在请求管理员授权…' : '安装并启动后台服务'}
                </Button>
                <span className="font-mono text-[11px]">
                  将请求管理员授权，把随应用打包的后台服务安装为 LaunchDaemon。
                </span>
              </div>
            ) : (
              <p className="border-2 border-ink bg-slab px-3 py-2 font-mono text-[11px] leading-[1.7]">
                {platform === 'windows'
                  ? 'Windows 后台服务与 WFP 执行层尚未启用；当前只保存本机规则配置。'
                  : '未找到随应用打包的后台服务程序。正式安装包会附带该程序；开发环境可先构建并运行 port-guard-service --dev，再通过 PORT_GUARD_SERVICE_SOCKET 指定 socket。'}
              </p>
            )}
          </div>
        )}

        {available && (
          <>
            <div className="grid gap-2 font-mono text-[11px] sm:grid-cols-2 lg:grid-cols-4">
              <InfoCell label="服务版本" value={`${status?.capabilities.platform ?? ''} · v${status?.capabilities.serviceVersion ?? ''}`} />
              <InfoCell label="引擎 / 采集" value={`${status?.capabilities.collector ?? '—'} · ${status?.collectorState ?? '—'}`} />
              <InfoCell label="今日事件" value={`${status?.eventsToday ?? 0} 条`} />
              <InfoCell label="丢弃 / 未解码 / 缺口" value={`${status?.droppedEvents ?? 0} / ${status?.undecodableEvents ?? 0} / ${status?.openGaps ?? 0}`} />
            </div>
            <p className="font-mono text-[11px] leading-[1.6]">
              采集：{status?.collectorMessage || '—'}
              {status?.policyMounted ? ` · 规则版本 ${status.policyVersion}` : ''}
            </p>
            {diagnostics.length > 0 && (
              <ul className="grid gap-1.5 border-2 border-ink bg-paper p-3 font-mono text-[11px] sm:grid-cols-2">
                {diagnostics.map(item => (
                  <li key={item.id} className="flex items-start gap-1.5">
                    <span
                      className={`mt-1 inline-block size-2 shrink-0 border border-ink ${
                        item.status === 'ok'
                          ? 'bg-acid-lime'
                          : item.status === 'warn'
                            ? 'bg-tangerine'
                            : 'bg-hot-pink'
                      }`}
                    />
                    <span>
                      <strong>{item.label}</strong>：{item.message}
                      {item.remedy ? `（${item.remedy}）` : ''}
                    </span>
                  </li>
                ))}
              </ul>
            )}
            <div className="flex flex-wrap items-center gap-2">
              <Button
                size="sm"
                onClick={() => void requestPlan()}
                disabled={planning || applying || enabledCount === 0}
              >
                {planning ? <Loader2 className="size-3.5 animate-spin" /> : <ShieldCheck className="size-3.5" />}
                {planning ? '正在校验规则…' : '预览并应用当前规则'}
              </Button>
              <Button
                size="sm"
                variant="secondary"
                onClick={() => setClearDialogOpen(true)}
                disabled={clearing || (!mounted && !status?.policyVersion)}
              >
                <ShieldOff className="size-3.5" />
                撤销系统规则
              </Button>
              <Button size="sm" variant="ghost" onClick={() => void overview.refetch()} disabled={overview.isFetching}>
                <RefreshCw className={`size-3.5 ${overview.isFetching ? 'animate-spin' : ''}`} />
                刷新状态
              </Button>
              <Button
                size="sm"
                variant="danger-ghost"
                className="ml-auto"
                onClick={() => setConfirmUninstall(true)}
                disabled={installing}
              >
                卸载后台服务
              </Button>
            </div>
            {enabledCount === 0 && (
              <p className="font-mono text-[11px] text-hot-pink">至少启用一条端口规则后才能应用到系统防火墙。</p>
            )}
          </>
        )}

        {plan && (
          <div className="space-y-2 border-2 border-ink bg-paper p-3">
            <strong className="block font-mono text-[11px] font-bold">
              确认应用计划 · 版本 {plan.policyVersion}
            </strong>
            <ul className="space-y-1 font-mono text-[11px]">
              {plan.diff.map((line, index) => (
                <li key={index} className="border-l-4 border-ink bg-slab px-2 py-1">{line}</li>
              ))}
            </ul>
            {plan.warnings.length > 0 && (
              <ul className="space-y-1 font-mono text-[11px] text-hot-pink">
                {plan.warnings.map((warning, index) => (
                  <li key={index}>警告：{warning}</li>
                ))}
              </ul>
            )}
            {plan.stateClearPorts.length > 0 && (
              <p className="font-mono text-[11px] leading-[1.6]">
                被移出白名单的单 IP 来源会尝试精确清理端口 {[...new Set(plan.stateClearPorts)].join('、')} 上已有连接状态；不会执行全量状态清理。
              </p>
            )}
            <div className="flex flex-wrap gap-2 pt-1">
              <Button size="sm" onClick={() => void confirmApply()} disabled={applying}>
                {applying ? <Loader2 className="size-3.5 animate-spin" /> : <CheckCircle2 className="size-3.5" />}
                {applying ? '正在应用…' : '确认应用'}
              </Button>
              <Button size="sm" variant="ghost" onClick={() => setPlan(null)} disabled={applying}>
                取消
              </Button>
            </div>
          </div>
        )}

        {result && (
          <div className="space-y-1.5 border-2 border-ink bg-slab p-3 font-mono text-[11px] leading-[1.6]">
            <strong className="flex items-center gap-1.5">
              {result.mounted ? (
                <CheckCircle2 className="size-3.5 text-ink" strokeWidth={2.6} />
              ) : (
                <CircleAlert className="size-3.5 text-hot-pink" strokeWidth={2.6} />
              )}
              应用结果：{result.mounted ? `已挂载版本 ${result.policyVersion}` : '未确认挂载'}
            </strong>
            {result.warnings.map((warning, index) => (
              <p key={index}>警告：{warning}</p>
            ))}
            {result.stateClear.map((outcome, index) => (
              <p key={`${outcome.port}-${index}`}>
                端口 {outcome.port} 状态清理：{outcome.status} · {outcome.detail}
              </p>
            ))}
          </div>
        )}

        {error && (
          <p role="alert" className="border-2 border-ink bg-tangerine px-3 py-2 font-mono text-[11px] leading-[1.6]">
            {error}
          </p>
        )}
      </div>

      {clearDialogOpen && (
        <ConfirmDialog
          title="撤销系统防火墙规则？"
          description="将移除本软件挂载的规则并停止对应采集；电脑原有防火墙规则和其他程序不受影响。"
          confirmLabel="撤销系统规则"
          danger
          busy={clearing}
          onCancel={() => setClearDialogOpen(false)}
          onConfirm={() => void confirmClear()}
        />
      )}
      {confirmUninstall && (
        <ConfirmDialog
          title="卸载后台服务？"
          description="将停止并移除 LaunchDaemon 与服务程序，并清空本软件挂载的防火墙 anchor；事件数据库与日志保留。"
          confirmLabel="卸载后台服务"
          danger
          busy={installing}
          onCancel={() => setConfirmUninstall(false)}
          onConfirm={() => void uninstall()}
        />
      )}
    </Card>
  )
}

function InfoCell({ label, value }: { label: string; value: string }) {
  return (
    <div className="border-2 border-ink bg-paper px-2.5 py-2">
      <span className="block font-bold uppercase tracking-[0.08em]">{label}</span>
      <span className="mt-0.5 block truncate" title={value}>{value}</span>
    </div>
  )
}
