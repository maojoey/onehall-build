import { useState } from "react"
import { ArrowRight, Monitor, UserRound } from "lucide-react"
import { branches, call, primaryAssistant, type Branches, type Hall } from "./api"
import { DispatchTrace, type Out } from "./dispatch-trace"
import { Badge, Card, Empty, Err, Page, Refresh, StatusBadge, useLoad, usePollWhile } from "./ui"

type Peer = { role?: string; hallId?: string; name?: string; alias?: string; online?: boolean; self?: boolean; unreachable?: string }
type Member = { memberId: string; name: string; isHead?: boolean; isDefault?: boolean; activity?: string }

function MachineAssistant({ branch, revision }: { branch: Hall; revision: number }) {
  const primary = useLoad(() => primaryAssistant(branch), [branch, revision])
  usePollWhile(true, primary.reload, 15000)
  return <div className="machine-assistant"><UserRound size={18} aria-hidden="true" />
    <div><small>Codeg 主助手</small><strong>{primary.error ? "读取失败" : primary.data ? primary.data.name ?? "未设置" : "读取中…"}</strong>
      <Err text={primary.error} /></div></div>
}

// Cross-hall discovery includes siblings. The browser gateway can only
// address its own Codeg (null) and its directly registered branches.
function assistantRoute(peer: Peer, hall: Hall, gateway: Branches | null): Hall | undefined {
  if (peer.self) return hall
  if (gateway?.self?.role !== "hq") return undefined
  if (peer.role === "hq" || peer.alias === "@hq") return null
  return gateway.branches.find(b => b.enabled && b.online && b.name === peer.name
    && (!peer.hallId || peer.hallId === b.hallId))?.name
}

function Roster({ hall, peer, revision }: { hall: Hall; peer: Peer; revision: number }) {
  const roster = useLoad(() => call<Member[]>(hall, "cross", "members", { hall: peer.alias || peer.name }), [hall, peer.name, peer.alias, revision])
  usePollWhile(true, roster.reload, 15000)
  return <><Err text={roster.error} />{!roster.error && roster.data && <p className="sub">默认接单：{roster.data.find(m => m.isDefault ?? m.isHead)?.name ?? "未配置接单助手"}</p>}{!roster.error && (roster.data?.length
    ? <ul className="map-members">{roster.data.map(m => <li key={m.memberId}>{m.name}{m.isHead && " · 堂主"} {m.activity === "idle" ? <Badge tone="neutral">空闲</Badge> : m.activity && <StatusBadge status={m.activity} />}</li>)}</ul>
    : <p className="sub">{roster.data ? "暂无启用成员" : "正在读取成员…"}</p>)}</>
}

export function TeamMap({ hall }: { hall: Hall }) {
  const gateway = useLoad(branches, [])
  usePollWhile(true, gateway.reload, 15000)
  const directory = useLoad(() => call<Peer[]>(hall, "cross", "halls"), [hall])
  const orders = useLoad(() => call<Out[]>(hall, "cross", "outbox", { limit: 100 }), [hall])
  const [revision, setRevision] = useState(0)
  const [selected, select] = useState<string | null>(null)
  usePollWhile(true, orders.reload, 5000)
  usePollWhile(true, directory.reload, 15000)
  const order = orders.data?.find(o => o.requestId === selected)
  const local = directory.data?.find(peer => peer.self)?.name ?? hall ?? "本堂"
  return <Page title="团队图" desc="查看各堂成员和当前堂最近 100 条派单。选择任务可查看回执和会话。">
    <Card title="机器与助手" actions={<Refresh onClick={() => { gateway.reload(); directory.reload(); orders.reload(); setRevision(n => n + 1) }} />}>
      <Err text={directory.error} />
      {!directory.error && <div className="map-halls">{directory.data?.map(peer => {
        const route = assistantRoute(peer, hall, gateway.error ? null : gateway.data)
        return peer.name ? <section key={peer.hallId ?? peer.name}><h3><Monitor size={18} aria-hidden="true" /> {peer.name} <Badge tone={peer.online === false ? "neutral" : "info"}>{peer.online === false ? "离线" : peer.online || peer.self ? "在线" : "状态未知"}</Badge></h3>
            {peer.online !== false && (route !== undefined
              ? <MachineAssistant key={route ?? "@local"} branch={route} revision={revision} />
              : <p className="sub">Codeg 主助手 · <span>{gateway.error ? "网关目录读取失败" : !gateway.data ? "读取中…" :
                  gateway.data.self?.role === "branch" ? "请在总堂管理页查看" : "当前网关无法直连"}</span></p>)}
            {peer.online !== false && <Roster hall={hall} peer={peer} revision={revision} />}</section>
        : <Err key="directory-error" text={peer.unreachable ?? null} />
      })}</div>}
    </Card>
    <Card title="派单关系">
      <Err text={orders.error} />
      {!orders.error && orders.data?.length === 0 && <Empty text="当前堂还没有派单。" />}
      {!orders.error && orders.data?.map(o => <button key={o.requestId} aria-pressed={selected === o.requestId}
        className="map-edge" onClick={() => select(o.requestId)}>
        <span>{local} / {o.originMember || "未记录"}</span>
        <span className="map-task"><span>{o.title}</span><StatusBadge status={o.status} /><ArrowRight aria-label="派给" size={16} /></span>
        <span>{o.targetHall} / {o.targetMember || "堂主"}</span>
      </button>)}
    </Card>
    {!orders.error && order && <DispatchTrace key={order.requestId} hall={hall} order={order} close={() => select(null)} />}
  </Page>
}

export function profile(name: string, hq: boolean) {
  if (hq) return ["hq", "总堂负责协调跨堂任务、管理授权和汇总各堂回执。"]
  if (/intel.?mac/i.test(name)) return ["intel", "负责 Intel Mac 本机工作、macOS Ventura 兼容验证和桌面端验收。"]
  if (/windows|\bwin\b/i.test(name)) return ["win", "负责 Windows 本机任务、桌面应用操作和 Windows 端验收。"]
  if (/mac(book)?[ .-]*pro/i.test(name)) return ["arm", "负责 Apple Silicon 本机工作、应用兼容验证和 Mac 端验收。"]
  return ["branch", "接收授权范围内的跨堂任务，在本机执行并返回结果。"]
}

export function Overview() {
  const directory = useLoad(branches, [])
  usePollWhile(true, directory.reload, 15000)
  const [revision, refresh] = useState(0)
  const data = directory.data
  const halls = data ? [
    ...(data.self ? [{ name: data.self.name, hallId: null, online: true }] : []),
    ...data.branches.filter(b => b.enabled),
  ] : []
  return <Page title="各堂概览" desc="查看每台机器的职责、主助手和默认接单成员。">
    <Err text={directory.error} />
    {!directory.error && data && <Card title={halls.filter(h => h.online).length + " / " + halls.length + " 堂在线"}
      actions={<Refresh onClick={() => { directory.reload(); refresh(n => n + 1) }} />}>
      <div className="map-halls hall-profiles">{halls.map(h => {
        const [tone, description] = profile(h.name, h.hallId === null && data.self?.role === "hq")
        const branch = h.hallId === null ? null : h.name
        return <section key={h.hallId ?? "@local"} data-tone={tone}>
          <h3><Monitor size={18} aria-hidden="true" />{h.name}
            <Badge tone={h.online ? "ok" : "neutral"}>{h.online ? "在线" : "离线"}</Badge></h3>
          <p className="hall-description">{description}</p>
          {h.online && <>
            <MachineAssistant branch={branch} revision={revision} />
            <Roster hall={branch} peer={{ name: h.name }} revision={revision} />
          </>}
        </section>
      })}</div>
    </Card>}
  </Page>
}
