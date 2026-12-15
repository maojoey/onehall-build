import { useState } from "react"
import { call, type Hall } from "./api"
import { DispatchTrace, type Out } from "./dispatch-trace"
import { Attach } from "./attach"
import { FileLinks } from "./files"
import {
  Act, Card, DecisionBadge, directionLabel, Empty, engineLabel, Err, eventLabel, Field, MODES,
  Page, Refresh, short, StatusBadge, Table, Time, tierLabel, useLoad, usePollWhile, Badge,
} from "./ui"

type Item = {
  itemId: string
  originHall: string
  originMember: string
  title: string
  body: string
  status: string
  revision: number
  tier: string
  position: number
  filesPending: number
  targetMember: string | null
}

// What the other halls have sent here, in the order it will run.
export function Queue({ hall }: { hall: Hall }) {
  const { data, error, reload } = useLoad(
    () => call<Item[]>(hall, "cross", "queue", { limit: 100 }),
    [hall]
  )
  usePollWhile((data ?? []).some((i) => ["queued", "running", "paused"].includes(i.status)), reload)
  const needsHead = !!data?.some(it => it.status === "queued" && !it.targetMember)
  const binding = useLoad(() => needsHead
    ? call<{isDefault?: boolean; isHead?: boolean}[]>(hall, "cross", "members")
    : Promise.resolve(null), [hall, needsHead])
  usePollWhile(needsHead, binding.reload, 5000)
  const x = (op: string, it: Item, extra = {}) =>
    call(hall, "cross", op, { itemId: it.itemId, expectedRevision: it.revision, ...extra })
  return (
    <Page title="收到的活" desc="每单由独立子代理执行，本机最多同时运行五单。">
      <Card
        flush
        actions={
          <div className="row">
            <Act small label="暂停队列" run={() => call(hall, "cross", "queue_pause")} done={reload} />
            <Act small label="恢复队列" run={() => call(hall, "cross", "queue_resume")} done={reload} />
            <Refresh onClick={reload} />
          </div>
        }
      >
        <Err text={error} />
        {data?.length === 0 ? (
          <Empty text="队列是空的。" />
        ) : (
          data && (
            <Table head={["来自", "标题", "权限", "状态", ""]}>
              {data.map((it, i) => (
                <tr key={it.itemId}>
                  <td className="nowrap">
                    {it.originHall}
                    <span className="muted"> / </span>
                    {it.originMember}
                  </td>
                  <td className="wrap" title={it.body}>
                    {short(it.title, 40)}
                  </td>
                  <td>
                    <Badge tone={it.tier === "workspace" ? "info" : "neutral"}>{tierLabel(it.tier)}</Badge>
                  </td>
                  <td>
                    <StatusBadge status={it.status} />
                    {it.status === "queued" && it.filesPending > 0 && <p className="sub">等待附件接收</p>}
                    {it.status === "queued" && !it.targetMember && !binding.error && binding.data && !binding.data.some(m => m.isDefault ?? m.isHead) &&
                      <p className="sub">等待配置默认接单助手</p>}
                  </td>
                  <td className="actions">
                    {it.status === "queued" && (
                      <>
                        <Act small label="上移" disabled={i === 0} run={() => x("queue_move", it, { toIndex: i - 1 })} done={reload} />
                        <Act small label="下移" run={() => x("queue_move", it, { toIndex: i + 1 })} done={reload} />
                        <Act small label="暂停" run={() => x("queue_pause_item", it)} done={reload} />
                      </>
                    )}
                    {it.status === "paused" && (
                      <Act small label="继续" run={() => x("queue_resume_item", it)} done={reload} />
                    )}
                    {["queued", "paused", "running"].includes(it.status) && (
                      <Act small danger label="取消" run={() => x("queue_cancel", it)} done={reload} />
                    )}
                  </td>
                </tr>
              ))}
            </Table>
          )
        )}
      </Card>
    </Page>
  )
}

type HallInfo = { name: string; alias?: string; online?: boolean; self?: boolean; unreachable?: string }
type PeerMember = { name: string; role?: string; engine?: string; model?: string; isHead?: boolean }

const CUSTOM = "\u0000custom"

function TeamRoster({ hall, peer, revision, pick }: {
  hall: Hall
  peer: HallInfo
  revision: number
  pick: (target: string, member: string) => void
}) {
  const target = peer.alias || peer.name
  const members = useLoad(
    async () => {
      const rows = peer.online === false ? [] : await call<PeerMember[]>(hall, "cross", "members", { hall: target })
      return { rows, checked: new Date().toISOString() }
    },
    [hall, target, peer.online, revision]
  )
  return (
    <Card title={peer.name} desc={peer.online === false ? "分堂离线" : peer.self ? "本堂" : undefined}>
      {peer.online !== false && members.data && <p className="sub">上次读到名单 <Time at={members.data.checked} /></p>}
      <Err text={members.error} />
      {peer.online !== false && !members.error && (
        members.data?.rows.length ? (
          <Table head={["成员", "角色", "引擎", "模型", ""]}>
            {members.data.rows.map((m) => (
              <tr key={m.name}>
                <td>{m.name}</td><td>{m.isHead || m.role === "head" ? "堂主" : "成员"}</td>
                <td>{m.engine ? engineLabel(m.engine) : "未提供"}</td><td>{m.model || "未上报"}</td>
                <td><button onClick={() => pick(target, m.name)}>选用 {m.name}</button></td>
              </tr>
            ))}
          </Table>
        ) : <Empty text={members.data ? "暂无启用的成员" : "正在读取成员…"} />
      )}
    </Card>
  )
}

export function Team({ hall }: { hall: Hall }) {
  return <Dispatch hall={hall} team />
}

// Send work to another hall, and follow what was sent.
export function Dispatch({ hall, team = false }: { hall: Hall; team?: boolean }) {
  const out = useLoad(() => call<Out[]>(hall, "cross", "outbox", { limit: 50 }), [hall])
  const halls = useLoad(() => call<HallInfo[]>(hall, "cross", "halls"), [hall])
  // A stop, a finish or a late file shows up without a manual refresh.
  usePollWhile(
    (out.data ?? []).some((o) => ["sending", "queued", "running"].includes(o.status) || (o.filesPending ?? 0) > 0 || (o.resultPending ?? 0) > 0),
    out.reload
  )
  const [f, setF] = useState({
    targetHall: "",
    targetMember: "",
    mode: "queue",
    title: "",
    body: "",
  })
  const [traceId, setTraceId] = useState<string | null>(null)
  const selectedOrder = out.data?.find(o => o.requestId === traceId)
  const [rosterRevision, setRosterRevision] = useState(0)
  const [custom, setCustom] = useState(false)
  const [files, setFiles] = useState<{ ids: string[]; busy: boolean }>({ ids: [], busy: false })
  const [round, setRound] = useState(0)
  // The target's members: a failure just falls back to typing the name.
  const members = useLoad(
    () =>
      f.targetHall
        ? call<PeerMember[]>(hall, "cross", "members", { hall: f.targetHall }).then(
            (m) => (Array.isArray(m) ? m : []),
            () => [] as PeerMember[]
          )
        : Promise.resolve([] as PeerMember[]),
    [hall, f.targetHall]
  )
  const list = members.data ?? []
  const pick = list.length > 0 && !custom
  return (
    <Page title={team ? "团队" : "派活"} desc={team ? "按堂选成员，派单后在本页查看结果。" : "把活派给别的堂，并跟踪结果。"}>
      {team && <>
        <Refresh onClick={() => { halls.reload(); setRosterRevision((n) => n + 1) }} />
        {halls.data?.map((peer) => peer.name ? (
          <TeamRoster key={peer.name} hall={hall} peer={peer} revision={rosterRevision} pick={(targetHall, targetMember) => {
            setCustom(false)
            setF({ ...f, targetHall, targetMember })
          }} />
        ) : <Err key="unreachable" text={peer.unreachable ?? null} />)}
      </>}
      <Card title="派给别的堂">
        <Err text={halls.error} />
        <div className="form">
          <Field label="对方的堂">
            <select
              value={f.targetHall}
              onChange={(e) => {
                setCustom(false)
                setF({ ...f, targetHall: e.target.value, targetMember: "" })
              }}
            >
              <option value="">选择堂</option>
              {(halls.data ?? [])
                .filter((h) => h.name)
                .map((h) => (
                  <option key={h.name} value={h.alias || h.name}>
                    {h.name}
                  </option>
                ))}
            </select>
          </Field>
          <Field label="对方成员">
            {pick ? (
              <select
                value={f.targetMember}
                onChange={(e) => {
                  if (e.target.value === CUSTOM) {
                    setCustom(true)
                    setF({ ...f, targetMember: "" })
                  } else setF({ ...f, targetMember: e.target.value })
                }}
              >
                <option value="">选择成员</option>
                {list.map((m) => (
                  <option key={m.name} value={m.name}>
                    {m.name}
                    {m.isHead || m.role === "head" ? "（堂主）" : ""}
                    {m.engine ? ` · ${engineLabel(m.engine)}` : ""}
                  </option>
                ))}
                <option value={CUSTOM}>手动输入…</option>
              </select>
            ) : (
              <input
                placeholder={f.targetHall ? "成员名字" : "先选择堂"}
                value={f.targetMember}
                onChange={(e) => setF({ ...f, targetMember: e.target.value })}
              />
            )}
          </Field>
          <Field label="方式">
            <select value={f.mode} onChange={(e) => setF({ ...f, mode: e.target.value })}>
              {Object.entries(MODES).map(([k, v]) => (
                <option key={k} value={k}>
                  {v}
                </option>
              ))}
            </select>
          </Field>
          <Field label="标题" full>
            <input value={f.title} onChange={(e) => setF({ ...f, title: e.target.value })} />
          </Field>
          <Field label="内容" full>
            <textarea rows={5} value={f.body} onChange={(e) => setF({ ...f, body: e.target.value })} />
          </Field>
          <div className="full">
            <Attach hall={hall} reset={round} onChange={(ids, busy) => setFiles({ ids, busy })} />
          </div>
        </div>
        <div className="form-actions">
          <Act
            primary
            label="派出"
            disabled={!f.targetHall || !f.targetMember || !f.title || files.busy}
            run={() => call(hall, "cross", "dispatch", { ...f, uploads: files.ids })}
            done={() => {
              setF({ ...f, title: "", body: "" })
              setRound((n) => n + 1)
              out.reload()
            }}
          />
          {files.busy && <span className="sub">文件还在上传，传完才能派出。</span>}
        </div>
      </Card>
      {selectedOrder && <DispatchTrace key={selectedOrder.requestId} hall={hall} order={selectedOrder} close={() => setTraceId(null)} />}
      <Card title="已派出" flush actions={<Refresh onClick={out.reload} />}>
        <Err text={out.error} />
        {out.data?.length === 0 ? (
          <Empty text="还没派出过活。" />
        ) : (
          out.data && (
            <Table head={["去向", "标题", "状态", "说明", ""]}>
              {out.data.map((o) => (
                <tr key={o.requestId}>
                  <td className="nowrap">
                    {o.targetHall}
                    <span className="muted"> / </span>
                    {o.targetMember}
                  </td>
                  <td className="wrap"><button className="link" onClick={() => setTraceId(o.requestId)}>{short(o.title, 40)}</button></td>
                  <td>
                    <StatusBadge status={o.status} />
                  </td>
                  <td className="sub wrap" title={o.result}>
                    {short(o.reason || o.result, 50)}
                    {(o.filesPending ?? 0) > 0 && <div>附件还在传（{o.filesPending}）</div>}
                    {(o.resultPending ?? 0) > 0 && <div>结果文件还在收（{o.resultPending}）</div>}
                    <FileLinks hall={hall} json={o.resultFiles} label="结果文件" />
                  </td>
                  <td className="actions">
                    {["sending", "queued", "running"].includes(o.status) && (
                      <Act small danger label="叫停" run={() => call(hall, "cross", "cancel_sent", { requestId: o.requestId })} done={out.reload} />
                    )}
                  </td>
                </tr>
              ))}
            </Table>
          )
        )}
      </Card>
    </Page>
  )
}

type Grant = {
  grantId: string
  originHall: string
  originMember: string
  tier: string
  revision: number
  revokedAt: string | null
}

export function Grants({ hall }: { hall: Hall }) {
  const { data, error, reload } = useLoad(() => call<Grant[]>(hall, "cross", "grants"), [hall])
  const [f, setF] = useState({ originHall: "", originMember: "", tier: "all" })
  const halls = useLoad(() => call<HallInfo[]>(hall, "cross", "halls"), [hall])
  const peers = (halls.data ?? []).filter((peer) => peer.name && !peer.self)
  const peer = peers.find((item) => item.name === f.originHall)
  const members = useLoad(async () => ({
    peer: peer?.name,
    rows: peer && peer.online !== false
      ? await call<PeerMember[]>(hall, "cross", "members", { hall: peer.alias || peer.name })
      : [],
  }), [hall, peer?.name, peer?.alias, peer?.online])
  const roster = members.data?.peer === peer?.name ? members.data?.rows ?? [] : []
  const live = (data ?? []).filter((g) => !g.revokedAt)
  return (
    <Page title="授权" desc="决定谁可以把活派到这个堂来。">
      <Card title="谁可以派活过来" flush>
        <div className="card-body" style={{ paddingTop: 0 }}>
          <p className="sub">
            “全部”表示对方的活可以不经确认改文件、执行命令；“工作区”只允许在成员目录内写（仅 Codex）。
          </p>
        </div>
        <Err text={error} />
        {data && live.length === 0 ? (
          <Empty text="还没有授权，别的堂派不了活过来。" />
        ) : (
          data && (
            <Table head={["堂", "成员", "权限", ""]}>
              {live.map((g) => (
                <tr key={g.grantId}>
                  <td>{g.originHall}</td>
                  <td>{g.originMember === "*" ? <span className="muted">所有成员</span> : g.originMember}</td>
                  <td>
                    <Badge tone={g.tier === "workspace" ? "info" : "warn"}>{tierLabel(g.tier)}</Badge>
                  </td>
                  <td className="actions">
                    <Act
                      small
                      danger
                      label="收回"
                      run={() => call(hall, "cross", "revoke", { grantId: g.grantId, expectedRevision: g.revision })}
                      done={reload}
                    />
                  </td>
                </tr>
              ))}
            </Table>
          )
        )}
      </Card>
      <Card title="新增授权">
        <div className="form">
          <Field label="堂的名字">
            <select aria-label="堂的名字" value={f.originHall} onChange={(e) => setF({ ...f, originHall: e.target.value, originMember: "" })}>
              <option value="">选择堂</option>
              {peers.map((item) => <option key={item.name} value={item.name}>{item.name}</option>)}
            </select>
            <Err text={halls.error} />
          </Field>
          <Field label="成员" hint={peer?.online === false ? "该堂离线，暂时无法读取成员名单。" : undefined}>
            <select aria-label="成员" disabled={!peer} value={f.originMember} onChange={(e) => setF({ ...f, originMember: e.target.value })}>
              <option value="">{peer ? "选择成员" : "先选择堂"}</option>
              <option value="*">所有成员</option>
              {roster.map((member) => <option key={member.name} value={member.name}>{member.name}</option>)}
            </select>
            <Err text={members.error} />
          </Field>
          <Field label="权限">
            <select aria-label="权限" value={f.tier} onChange={(e) => setF({ ...f, tier: e.target.value })}>
              <option value="all">全部</option>
              <option value="workspace">工作区（仅 Codex）</option>
            </select>
          </Field>
        </div>
        <div className="form-actions">
          <Act
            primary
            label="授权"
            disabled={!peer || !(f.originMember === "*" || roster.some((m) => m.name === f.originMember))}
            run={() => call(hall, "cross", "grant", f)}
            done={() => {
              setF({ ...f, originHall: "", originMember: "" })
              reload()
            }}
          />
        </div>
      </Card>
    </Page>
  )
}

type Audit = {
  auditId: number
  at: string
  direction: string
  event: string
  originHall: string
  originMember: string
  targetHall: string
  targetMember: string
  decision: string
  reason: string
}

const who = (h: string, m: string) => (h || m ? [h, m].filter(Boolean).join(" / ") : "—")

export function AuditLog({ hall }: { hall: Hall }) {
  const { data, error, reload } = useLoad(() => call<Audit[]>(hall, "cross", "audit", { limit: 200 }), [hall])
  return (
    <Page title="审计" desc="跨堂的每一次决定，通过的和被拒的都记在这里。">
      <Card flush actions={<Refresh onClick={reload} />}>
        <Err text={error} />
        {data?.length === 0 ? (
          <Empty text="还没有记录。" />
        ) : (
          data && (
            <Table head={["时间", "方向", "事件", "从", "到", "结论"]}>
              {data.map((a) => (
                <tr key={a.auditId}>
                  <td>
                    <Time at={a.at} />
                  </td>
                  <td>
                    <Badge tone="neutral">{directionLabel(a.direction)}</Badge>
                  </td>
                  <td className="nowrap">{eventLabel(a.event)}</td>
                  <td className="nowrap">{who(a.originHall, a.originMember)}</td>
                  <td className="nowrap">{who(a.targetHall, a.targetMember)}</td>
                  <td>
                    <DecisionBadge decision={a.decision} reason={a.reason} />
                  </td>
                </tr>
              ))}
            </Table>
          )
        )}
      </Card>
    </Page>
  )
}
