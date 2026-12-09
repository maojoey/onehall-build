import { useState } from "react"
import { ArrowRight } from "lucide-react"
import { call, type Hall } from "./api"
import { DispatchTrace, type Out } from "./dispatch-trace"
import { Badge, Card, Empty, Err, Page, Refresh, StatusBadge, useLoad, usePollWhile } from "./ui"

type Peer = { hallId?: string; name?: string; alias?: string; online?: boolean; self?: boolean; unreachable?: string }
type Member = { memberId: string; name: string; isHead?: boolean; activity?: string }

function Roster({ hall, peer, revision }: { hall: Hall; peer: Peer; revision: number }) {
  const roster = useLoad(() => call<Member[]>(hall, "cross", "members", { hall: peer.alias || peer.name }), [hall, peer.name, peer.alias, revision])
  usePollWhile(true, roster.reload, 15000)
  return <><Err text={roster.error} />{!roster.error && (roster.data?.length
    ? <ul className="map-members">{roster.data.map(m => <li key={m.memberId}>{m.name}{m.isHead && " · 堂主"} {m.activity === "idle" ? <Badge tone="neutral">空闲</Badge> : m.activity && <StatusBadge status={m.activity} />}</li>)}</ul>
    : <p className="sub">{roster.data ? "暂无启用成员" : "正在读取成员…"}</p>)}</>
}

export function TeamMap({ hall }: { hall: Hall }) {
  const directory = useLoad(() => call<Peer[]>(hall, "cross", "halls"), [hall])
  const orders = useLoad(() => call<Out[]>(hall, "cross", "outbox", { limit: 100 }), [hall])
  const [revision, setRevision] = useState(0)
  const [selected, select] = useState<string | null>(null)
  usePollWhile(true, orders.reload, 5000)
  usePollWhile(true, directory.reload, 15000)
  const order = orders.data?.find(o => o.requestId === selected)
  const local = directory.data?.find(peer => peer.self)?.name ?? hall ?? "本堂"
  return <Page title="团队图" desc="查看各堂成员和当前堂最近 100 条派单。选择任务可查看回执和会话。">
    <Card title="各堂成员" actions={<Refresh onClick={() => { directory.reload(); orders.reload(); setRevision(n => n + 1) }} />}>
      <Err text={directory.error} />
      {!directory.error && <div className="map-halls">{directory.data?.map(peer => peer.name
        ? <section key={peer.hallId ?? peer.name}><h3>{peer.name} <Badge tone={peer.online === false ? "neutral" : "info"}>{peer.online === false ? "离线" : peer.online || peer.self ? "在线" : "状态未知"}</Badge></h3>
            {peer.online !== false && <Roster hall={hall} peer={peer} revision={revision} />}</section>
        : <Err key="directory-error" text={peer.unreachable ?? null} />)}</div>}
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
