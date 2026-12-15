import { AnimatePresence, motion, useReducedMotion } from 'motion/react'
import {
  AlertTriangle,
  BellRing,
  Cable,
  CheckCircle2,
  ChevronRight,
  Database,
  FileText,
  HardDrive,
  Info,
  Loader2,
  Lock,
  RotateCcw,
  ScrollText,
  Server,
  Settings2,
  ShieldCheck,
  Terminal,
  Wrench,
} from 'lucide-react'
import { useQueryClient } from '@tanstack/react-query'
import { useEffect, useRef, useState } from 'react'
import type { ReactNode } from 'react'
import { toast } from 'sonner'
import type { AppInfo } from '../bridge'
import { installService, uninstallService } from '../bridge'
import type { Operation, Preferences, Rule } from '../data'
import { downloadFile, formatTime, toCsv } from '../data'
import type { PlatformId } from '../lib/platform'
import { detectPlatform, platformCopy } from '../lib/platform'
import { cn } from '../lib/utils'
import { useReturnFocus } from '../hooks/use-return-focus'
import { useAccessLogs } from '../hooks/use-access-logs'
import { useServiceOverview } from '../hooks/use-service'
import { ConfirmDialog } from '../components/feedback/confirm-dialog'
import { PageHeader } from '../components/shared/page-header'
import { Segmented } from '../components/shared/segmented'
import { Button } from '../components/ui/button'
import { Card, CardHeader } from '../components/ui/card'
import { Select } from '../components/ui/select'
import { Switch } from '../components/ui/switch'

type Props = {
  preferences: Preferences
  rules: Rule[]
  operations: Operation[]
  desktop: boolean
  appInfo: AppInfo | null
  onSave: (preferences: Preferences) => void
  onReset: () => void
  saveState: 'idle' | 'saving' | 'saved' | 'error'
  storageError: boolean
}

const interfaceCatalog: Record<
  PlatformId,
  { value: string; label: string; hint: string }[]
> = {
  macos: [
    { value: 'en0', label: 'en0 · Wi-Fi', hint: '当前默认网络接口' },
    { value: 'en1', label: 'en1 · 以太网', hint: '有线网络适配器' },
    { value: 'en2', label: 'en2 · 其他', hint: '请在系统中确认接口名称' },
  ],
  windows: [
    { value: '以太网', label: '以太网 · Ethernet', hint: 'Windows 网络连接' },
    { value: 'Wi-Fi', label: 'Wi-Fi · WLAN', hint: '无线网络适配器' },
  ],
  other: [{ value: '默认接口', label: '默认接口', hint: '使用系统默认路由' }],
}

const logInterfaceCatalog: Record<PlatformId, string[]> = {
  macos: ['pflog0', 'pflog1', 'pflog2', 'pflog7'],
  windows: ['WFP Net Events'],
  other: ['系统日志'],
}

export default function Settings({
  preferences,
  rules,
  operations,
  desktop,
  appInfo,
  onSave,
  onReset,
  saveState,
  storageError,
}: Props) {
  const [draft, setDraft] = useState<Preferences>(preferences)
  const [confirmReset, setConfirmReset] = useState(false)
  const [saved, setSaved] = useState(false)
  const savedTimer = useRef<number | undefined>(undefined)
  const reduceMotion = useReducedMotion()
  const resetFocus = useReturnFocus()
  const dirty = JSON.stringify(draft) !== JSON.stringify(preferences)
  const saving = desktop && saved && saveState === 'saving'
  const failed = desktop && saved && saveState === 'error'
  const copy = platformCopy(detectPlatform(appInfo?.platform))
  const logs = useAccessLogs(!storageError)
  const overview = useServiceOverview(!storageError)
  const queryClient = useQueryClient()
  const [serviceBusy, setServiceBusy] = useState(false)
  const [confirmUninstall, setConfirmUninstall] = useState(false)
  const serviceStatus = overview.data?.status ?? null
  const serviceAvailable = overview.data?.available === true
  const serviceMounted = serviceAvailable && serviceStatus?.policyMounted === true
  const interfaces = interfaceCatalog[copy.id]
  const logInterfaces = logs.data?.interfaces.length ? logs.data.interfaces : logInterfaceCatalog[copy.id]

  async function handleInstallService() {
    setServiceBusy(true)
    try {
      const message = await installService()
      toast.success(message || '后台服务已安装并启动')
      await queryClient.invalidateQueries({ queryKey: ['service-overview'] })
    } catch (error) {
      toast.error(`安装后台服务失败：${String(error)}`)
    } finally {
      setServiceBusy(false)
    }
  }

  async function handleUninstallService() {
    setServiceBusy(true)
    try {
      const message = await uninstallService()
      setConfirmUninstall(false)
      toast.success(message || '后台服务已移除')
      await queryClient.invalidateQueries({ queryKey: ['service-overview'] })
    } catch (error) {
      toast.error(`卸载后台服务失败：${String(error)}`)
    } finally {
      setServiceBusy(false)
    }
  }

  const interfaceOptions = interfaces.some(item => item.value === draft.interface)
    ? interfaces
    : [...interfaces, { value: draft.interface, label: draft.interface, hint: '已保存的接口' }]

  useEffect(() => {
    setDraft(preferences)
  }, [preferences])

  useEffect(
    () => () => window.clearTimeout(savedTimer.current),
    [],
  )

  function update<K extends keyof Preferences>(key: K, value: Preferences[K]) {
    setDraft(current => ({ ...current, [key]: value }))
    setSaved(false)
  }

  function save() {
    onSave(draft)
    setSaved(true)
    window.clearTimeout(savedTimer.current)
    savedTimer.current = window.setTimeout(() => setSaved(false), 2600)
  }

  function resetDraft() {
    setDraft(preferences)
    setSaved(false)
  }

  function exportConfig() {
    downloadFile(
      `port-guard-config-${formatTime().slice(0, 10)}.json`,
      JSON.stringify(
        { version: 1, exportedAt: formatTime(), preferences, rules },
        null,
        2,
      ),
      'application/json',
    )
  }

  function exportOperations() {
    const rows: (string | number)[][] = [
      ['时间', '操作', '详情', '端口', '结果'],
      ...operations.map(operation => [
        operation.time,
        operation.action,
        operation.detail,
        operation.port ?? '',
        operation.result,
      ]),
    ]
    downloadFile(
      `port-guard-operations-${formatTime().slice(0, 10)}.csv`,
      `\uFEFF${toCsv(rows)}`,
      'text/csv;charset=utf-8',
    )
  }

  return (
    <div className="pb-14">
      <PageHeader
        label="Settings / 设置"
        title="设置"
        description="配置网络接口、日志存储与运行行为。涉及系统权限的变更会由后台服务执行。"
      />

      <div className="grid items-start gap-6 xl:grid-cols-[1.1fr_0.9fr] xl:gap-8">
        <div className="space-y-6">
          <Card>
            <SectionHeader
              icon={<Cable className="size-5" strokeWidth={2.6} />}
              title="网络与日志"
              description={`告诉 Port Guard 应该核对哪个接口、从哪里读取${copy.logLabel}。`}
            />

            <SettingRow
              title="受管网络接口"
              description="用于核对本机 IP 是否属于该接口；不是限制规则只在该接口生效。"
            >
              <Select
                value={draft.interface}
                onChange={event => update('interface', event.target.value)}
                aria-label="受管网络接口"
                className="w-full sm:w-[200px]"
              >
                {interfaceOptions.map(item => (
                  <option key={item.value} value={item.value}>
                    {item.label}
                  </option>
                ))}
              </Select>
            </SettingRow>

            <SettingRow
              title={`${copy.logLabel}接口`}
              description="从系统过滤层的事件源读取真实允许/拦截记录，不使用普通网卡抓包冒充。"
            >
              <Select
                value={draft.logInterface}
                onChange={event => update('logInterface', event.target.value)}
                aria-label={`${copy.logLabel}接口`}
                className="w-full sm:w-[200px]"
              >
                {[...new Set([...logInterfaces, draft.logInterface])].map(item => (
                  <option key={item} value={item}>
                    {item}
                  </option>
                ))}
              </Select>
            </SettingRow>

            <SettingRow
              title="日志保留"
              description="超过保留期的访问日志会自动清理。管理操作日志单独保存。"
            >
              <Segmented
                value={draft.retention}
                onChange={value => update('retention', value)}
                ariaLabel="日志保留天数"
                options={[
                  { value: '7', label: '7 天' },
                  { value: '14', label: '14 天' },
                  { value: '30', label: '30 天' },
                ]}
                className="w-full justify-between sm:w-auto"
              />
            </SettingRow>

            <SettingRow
              title="登录后自动启动"
              description="由后台服务安装状态决定：安装 LaunchDaemon 后随系统启动。"
            >
              <Switch
                checked={serviceAvailable}
                disabled
                onCheckedChange={value => update('launchAtLogin', value)}
                aria-label="登录后自动启动"
              />
            </SettingRow>
          </Card>

          <Card>
            <SectionHeader
              icon={<BellRing className="size-5" strokeWidth={2.6} />}
              title="提醒"
              description="只在需要你处理时提醒，不把每一次拦截都变成打扰。"
            />

            <SettingRow
              title="拦截通知"
              description="检测到新的拦截事件时弹出应用内提示，并发送系统通知（macOS 通知中心）。"
            >
              <Switch
                checked={draft.notifyBlocked}
                onCheckedChange={value => update('notifyBlocked', value)}
                aria-label="拦截通知"
              />
            </SettingRow>

            <SettingRow
              title="日志中断提醒"
              description="采集停止或出现日志缺口时弹出应用内提示，并发送系统通知（macOS 通知中心）。"
            >
              <Switch
                checked={draft.notifyLogGap}
                onCheckedChange={value => update('notifyLogGap', value)}
                aria-label="日志中断提醒"
              />
            </SettingRow>
          </Card>

          <div className="flex gap-3 border-2 border-ink bg-tangerine px-4 py-4 shadow-[4px_4px_0_0_#000]">
            <ShieldCheck className="mt-0.5 size-5 shrink-0" strokeWidth={2.6} />
            <div>
              <strong className="font-mono text-[11px] font-bold uppercase tracking-[0.08em]">
                权限边界
              </strong>
              <p className="mt-1 font-mono text-[12px] leading-[1.7]">
                界面只通过受限接口管理规则，不获得任意高权限命令执行能力。安装、规则挂载与卸载需要单独的系统授权和验收。
              </p>
            </div>
          </div>
        </div>

        <div className="space-y-6">
          <Card>
            <SectionHeader
              icon={<Server className="size-5" strokeWidth={2.6} />}
              title="运行状态"
              description={
                storageError
                  ? '界面无法读取本机 SQLite，当前没有加载数据；重试成功后会自动恢复。'
                  : serviceAvailable
                    ? '界面已连接本机 Rust / SQLite 与后台服务。'
                    : desktop
                      ? '界面已连接本机 Rust / SQLite；后台服务尚未运行。'
                      : '浏览器预览模式；后台服务状态来自本机 Rust 后端。'
              }
            />
            <div>
              <StatusRow
                icon={<Settings2 className="size-3.5" strokeWidth={2.6} />}
                label="后台服务"
                detail={
                  serviceAvailable
                    ? `${serviceStatus?.capabilities.platform ?? ''} · v${serviceStatus?.capabilities.serviceVersion ?? ''}`
                    : overview.data?.socket ?? copy.serviceLabel
                }
                value={overview.isPending ? '检查中' : serviceAvailable ? '运行中' : '未运行'}
                muted={!serviceAvailable}
                error={!serviceAvailable && !overview.isPending}
              />
              <StatusRow
                icon={<ShieldCheck className="size-3.5" strokeWidth={2.6} />}
                label={`${copy.engineName} 引擎`}
                detail={
                  serviceAvailable && serviceStatus
                    ? `${serviceStatus.capabilities.collector} · ${serviceStatus.capabilities.observesAllInbound ? '全部入站' : '仅受管端口'}`
                    : copy.engineDetail
                }
                value={
                  serviceAvailable && serviceStatus
                    ? serviceStatus.capabilities.canRemoveExistingState
                      ? '可撤销状态'
                      : '撤销受限'
                    : '未接入'
                }
                muted={!serviceAvailable}
              />
              <StatusRow
                icon={<ScrollText className="size-3.5" strokeWidth={2.6} />}
                label="日志采集"
                detail={
                  serviceAvailable
                    ? serviceStatus?.collectorMessage ?? '—'
                    : logs.data?.interface ?? logs.data?.message ?? '检查本机日志源'
                }
                value={logs.statusLabel}
                muted={!serviceAvailable && logs.mode !== 'legacy'}
              />
              <StatusRow
                icon={<Terminal className="size-3.5" strokeWidth={2.6} />}
                label="主规则挂载"
                detail={
                  serviceMounted
                    ? `版本 ${serviceStatus?.policyVersion ?? '—'}`
                    : serviceAvailable
                      ? '当前规则尚未应用'
                      : copy.rulesDetail
                }
                value={serviceMounted ? '已挂载' : '未挂载'}
                muted={!serviceMounted}
              />
              <StatusRow
                icon={<Database className="size-3.5" strokeWidth={2.6} />}
                label="本地存储"
                detail={
                  storageError
                    ? '无法读取本机 SQLite'
                    : appInfo?.database ?? '浏览器设计预览'
                }
                value={
                  storageError ? '异常' : desktop ? 'SQLite' : 'localStorage'
                }
                muted={!desktop || storageError}
                error={storageError}
              />
            </div>
          </Card>

          <Card>
            <SectionHeader
              icon={<Server className="size-5" strokeWidth={2.6} />}
              title="后台服务管理"
              description="后台服务以管理员权限运行，负责挂载规则和持续采集访问事件；界面只通过受限接口调用。"
            />
            <div className="space-y-3 px-4 py-4">
              {overview.isPending ? (
                <p className="font-mono text-[11px]">正在检查后台服务…</p>
              ) : serviceAvailable ? (
                <>
                  <div className="flex flex-wrap items-center gap-2">
                    <Button
                      size="sm"
                      variant="secondary"
                      onClick={() => void overview.refetch()}
                      disabled={overview.isFetching}
                    >
                      <Loader2 className={`size-3.5 ${overview.isFetching ? 'animate-spin' : ''}`} />
                      刷新诊断
                    </Button>
                    <Button
                      size="sm"
                      variant="danger-ghost"
                      onClick={() => setConfirmUninstall(true)}
                      disabled={serviceBusy}
                    >
                      卸载后台服务
                    </Button>
                    <span className="font-mono text-[11px]">
                      端点 {overview.data?.socket}
                    </span>
                  </div>
                  {overview.data?.diagnostics && overview.data.diagnostics.length > 0 && (
                    <ul className="divide-y-2 divide-ink border-2 border-ink bg-paper font-mono text-[11px]">
                      {overview.data.diagnostics.map(item => (
                        <li key={item.id} className="flex items-start gap-2 px-3 py-2">
                          <span
                            className={`mt-1 inline-block size-2 shrink-0 border border-ink ${
                              item.status === 'ok'
                                ? 'bg-acid-lime'
                                : item.status === 'warn'
                                  ? 'bg-tangerine'
                                  : 'bg-hot-pink'
                            }`}
                          />
                          <span className="min-w-0 flex-1 leading-[1.6]">
                            <strong>{item.label}</strong>：{item.message}
                            {item.remedy ? <span className="block">建议：{item.remedy}</span> : null}
                          </span>
                        </li>
                      ))}
                    </ul>
                  )}
                </>
              ) : (
                <>
                  <p role="status" className="font-mono text-[11px] leading-[1.7]">
                    {overview.data?.error ?? overview.error?.message ?? '后台服务未运行'}
                  </p>
                  {overview.data?.installSupported ? (
                    <div className="flex flex-wrap items-center gap-3">
                      <Button size="sm" onClick={() => void handleInstallService()} disabled={serviceBusy}>
                        {serviceBusy ? <Loader2 className="size-3.5 animate-spin" /> : <Wrench className="size-3.5" />}
                        {serviceBusy ? '正在请求管理员授权…' : '安装并启动后台服务'}
                      </Button>
                      <span className="font-mono text-[11px] leading-[1.6]">
                        将请求管理员授权，把随应用打包的后台服务安装为 LaunchDaemon。
                      </span>
                    </div>
                  ) : (
                    <p className="border-2 border-ink bg-slab px-3 py-2 font-mono text-[11px] leading-[1.7]">
                      {overview.data?.platform === 'windows'
                        ? 'Windows 后台服务与 WFP 执行层尚未启用；当前只保存本机规则配置。'
                        : '未找到随应用打包的后台服务程序。正式安装包会附带该程序；开发环境可先运行 python3 tools/desktop.py build 或手动启动 port-guard-service --dev，并通过 PORT_GUARD_SERVICE_SOCKET 指定 socket。'}
                    </p>
                  )}
                </>
              )}
            </div>
          </Card>

          <Card>
            <SectionHeader
              icon={<Database className="size-5" strokeWidth={2.6} />}
              title="数据与维护"
              description={
                desktop
                  ? '导出已保存的规则与操作记录；清空只影响本应用的 SQLite 存储。'
                  : '导出浏览器预览中的规则与日志，或清空本地预览状态。'
              }
            />
            <div>
              <DataAction
                icon={<FileText className="size-4" strokeWidth={2.6} />}
                title="导出配置"
                description="JSON · 规则与偏好设置"
                onClick={exportConfig}
              />
              <DataAction
                icon={<HardDrive className="size-4" strokeWidth={2.6} />}
                title="导出操作日志"
                description={`CSV · 最近 ${operations.length} 条`}
                onClick={exportOperations}
              />
              <DataAction
                icon={<RotateCcw className="size-4" strokeWidth={2.6} />}
                title="清空应用数据"
                description={
                  desktop
                    ? '清除本机 SQLite 状态，不会影响系统防火墙'
                    : '清除本地预览状态，不会影响系统防火墙'
                }
                danger
                onClick={() => {
                  resetFocus.capture()
                  setConfirmReset(true)
                }}
              />
            </div>
          </Card>

          <Card>
            <div className="flex items-center gap-3 px-4 py-4">
              <span className="grid size-12 shrink-0 place-items-center border-2 border-ink bg-ink text-acid-lime shadow-[4px_4px_0_0_#000]">
                <ShieldCheck className="size-6" strokeWidth={2.6} />
              </span>
              <div className="min-w-0 flex-1">
                <strong className="block font-sans text-[20px] font-black leading-none tracking-[-0.02em]">
                  Port Guard
                </strong>
                <span className="mt-1.5 block font-mono text-[11px] font-bold uppercase tracking-[0.1em]">
                  {desktop
                    ? '本机端口白名单 · 本机数据'
                    : '本机端口白名单 · 设计预览'}
                </span>
              </div>
              <span className="border border-ink bg-slab px-1.5 py-0.5 font-mono text-[11px] font-bold">
                v{appInfo?.version ?? '0.1.0'}
              </span>
            </div>
            <div className="flex flex-wrap items-center justify-between gap-2 border-t-2 border-ink bg-slab px-4 py-2.5 font-mono text-[11px] font-bold">
              <span>目标平台 macOS 13+ / Windows 10+</span>
              <span>
                {desktop
                  ? `${appInfo?.runtime === 'rust-http' ? '浏览器 / Rust' : 'Tauri 2'} · ${appInfo?.platform ?? copy.osLabel} ${appInfo?.arch ?? ''}`
                  : 'React + Tauri 方向'}
              </span>
            </div>
            <div className="flex items-start gap-2 border-t-2 border-ink px-4 py-3 font-mono text-[11px] leading-[1.6]">
              <Lock className="mt-0.5 size-3.5 shrink-0" strokeWidth={2.6} />
              <p>
                规则应用与后台服务安装通过受限接口执行，需要单独的系统授权；界面进程本身不会直接修改 {copy.engineName}。
              </p>
            </div>
          </Card>
        </div>
      </div>

      <AnimatePresence>
        {(dirty || saved || saving) && (
          <motion.div
            initial={reduceMotion ? false : { y: 20 }}
            animate={{ y: 0 }}
            exit={reduceMotion ? undefined : { y: 14 }}
            transition={{ duration: 0.16, ease: [0.22, 0.8, 0.28, 1] }}
            className="fixed bottom-24 left-1/2 z-50 w-[calc(100%-2rem)] max-w-[560px] -translate-x-1/2 lg:bottom-8 lg:left-[calc(50%+130px)]"
            role="status"
          >
            <div className="border-2 border-ink bg-paper p-3 shadow-[6px_6px_0_0_#000]">
              <div className="flex items-center gap-3">
                <span
                  className={cn(
                    'grid size-10 shrink-0 place-items-center border-2 border-ink',
                    failed
                      ? 'bg-hot-pink text-ink'
                      : saved
                        ? 'bg-electric-cyan text-ink'
                        : 'bg-tangerine text-ink',
                  )}
                >
                  {saving ? (
                    <Loader2 className="size-4 animate-spin" strokeWidth={2.6} />
                  ) : failed ? (
                    <AlertTriangle className="size-4" strokeWidth={2.6} />
                  ) : saved ? (
                    <CheckCircle2 className="size-4" strokeWidth={2.6} />
                  ) : (
                    <Info className="size-4" strokeWidth={2.6} />
                  )}
                </span>
                <div className="min-w-0 flex-1">
                  <strong className="block truncate font-mono text-[11px] font-bold uppercase tracking-[0.04em]">
                    {failed
                      ? '写入本机 SQLite 失败'
                      : saving
                        ? '正在写入本机 SQLite…'
                        : saved
                          ? desktop
                            ? '设置已保存到本机 SQLite'
                            : '设置已保存到本地预览'
                          : '有未保存的修改'}
                  </strong>
                  <p className="truncate font-mono text-[11px] leading-[1.5]">
                    {failed
                      ? '偏好已在界面更新，但未写入本机存储。请重试保存。'
                      : saving
                        ? '偏好已更新，正在写入本机存储。'
                        : saved
                          ? '偏好已经更新；不会修改系统网络配置。'
                          : desktop
                            ? '保存后才会写入本机 SQLite。'
                            : '保存后才会写入本地预览状态。'}
                  </p>
                </div>
                {!saved && (
                  <div className="flex shrink-0 items-center gap-2">
                    <Button variant="ghost" size="sm" onClick={resetDraft}>
                      放弃
                    </Button>
                    <Button size="sm" onClick={save}>
                      保存设置
                    </Button>
                  </div>
                )}
              </div>
            </div>
          </motion.div>
        )}
      </AnimatePresence>

      {confirmReset && (
        <ConfirmDialog
          title="清空应用数据？"
          description={
            desktop
              ? '本机 SQLite 中的规则、操作记录、已采集访问日志和设置都会被重置。该操作不会修改系统防火墙。'
              : '本机预览中的规则、操作日志和设置都会被重置。该操作只影响浏览器 localStorage，不会修改系统防火墙。'
          }
          confirmLabel="清空应用数据"
          danger
          onCancel={() => {
            setConfirmReset(false)
            resetFocus.restore()
          }}
          onConfirm={() => {
            setConfirmReset(false)
            setDraft(preferences)
            onReset()
            resetFocus.restore()
          }}
        />
      )}
      {confirmUninstall && (
        <ConfirmDialog
          title="卸载后台服务？"
          description="将停止并移除 LaunchDaemon 与服务程序，并清空本软件挂载的防火墙 anchor；事件数据库与日志保留。"
          confirmLabel="卸载后台服务"
          danger
          busy={serviceBusy}
          onCancel={() => setConfirmUninstall(false)}
          onConfirm={() => void handleUninstallService()}
        />
      )}
    </div>
  )
}

function SectionHeader({
  icon,
  title,
  description,
}: {
  icon: ReactNode
  title: string
  description: string
}) {
  return (
    <CardHeader className="items-start gap-3 border-b-2 border-ink bg-slab px-4 py-4">
      <span className="grid size-10 shrink-0 place-items-center border-2 border-ink bg-paper">
        {icon}
      </span>
      <div className="min-w-0 flex-1">
        <div className="flex flex-wrap items-center gap-2">
          <h2 className="font-sans text-[24px] font-black leading-[1.05] tracking-[-0.02em]">
            {title}
          </h2>
        </div>
        <p className="mt-1 font-mono text-[12px] leading-[1.6]">
          {description}
        </p>
      </div>
    </CardHeader>
  )
}

function SettingRow({
  title,
  description,
  children,
}: {
  title: string
  description: string
  children: ReactNode
}) {
  return (
    <div className="flex flex-col gap-3 border-t-2 border-ink px-4 py-4 first-of-type:border-t-0 sm:flex-row sm:items-center sm:justify-between sm:gap-6">
      <div className="min-w-0">
        <strong className="block font-mono text-[11px] font-bold">{title}</strong>
        <p className="mt-1 max-w-[430px] font-mono text-[12px] leading-[1.6]">
          {description}
        </p>
      </div>
      <div className="flex shrink-0 items-center sm:justify-end">{children}</div>
    </div>
  )
}

function StatusRow({
  icon,
  label,
  detail,
  value,
  muted,
  error,
}: {
  icon: ReactNode
  label: string
  detail: string
  value: string
  muted?: boolean
  error?: boolean
}) {
  return (
    <div className="flex items-center gap-2.5 border-t-2 border-ink px-4 py-3 first:border-t-0">
      <span className="grid size-7 shrink-0 place-items-center border-2 border-ink bg-paper">
        {icon}
      </span>
      <span className="font-mono text-[12px] font-bold">{label}</span>
      <span className="ml-auto hidden max-w-[160px] truncate font-mono text-[11px] sm:block">
        {detail}
      </span>
      <span
        className={cn(
          'inline-flex shrink-0 items-center gap-1.5 border-2 border-ink px-1.5 py-px font-mono text-[11px] font-bold',
          error
            ? 'bg-hot-pink text-ink'
            : muted
              ? 'bg-slab text-ink'
              : 'bg-acid-lime text-ink',
        )}
      >
        <span
          className={cn(
            'size-1.5 border border-current',
            error ? 'bg-paper' : muted ? 'bg-ink' : 'bg-ink',
          )}
        />
        {value}
      </span>
    </div>
  )
}

function DataAction({
  icon,
  title,
  description,
  danger,
  onClick,
}: {
  icon: ReactNode
  title: string
  description: string
  danger?: boolean
  onClick: () => void
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cn(
        'group flex w-full items-center gap-3 border-t-2 border-ink px-4 py-3.5 text-left transition-colors duration-150 first:border-t-0',
        danger ? 'hover:bg-hot-pink hover:text-ink' : 'hover:bg-acid-lime',
      )}
    >
      <span
        className={cn(
          'grid size-9 shrink-0 place-items-center border-2 border-ink bg-paper text-ink',
        )}
      >
        {icon}
      </span>
      <span className="min-w-0 flex-1">
        <strong
          className={cn(
            'block font-mono text-[11px] font-bold',
            danger && 'text-hot-pink group-hover:text-paper',
          )}
        >
          {title}
        </strong>
        <small className="mt-0.5 block font-mono text-[11px]">
          {description}
        </small>
      </span>
      <ChevronRight className="size-4 shrink-0 transition-transform duration-150 group-hover:translate-x-1" strokeWidth={3} />
    </button>
  )
}
