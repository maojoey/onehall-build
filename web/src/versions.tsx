import { Releases } from "./releases"
import { useState } from "react"
import { ArrowUpCircle, Monitor } from "lucide-react"
import { branches, call, type Hall } from "./api"
import { profile } from "./team-map"
import { Badge, Card, Err, Page, Refresh, Table, useLoad, usePollWhile } from "./ui"

const names = { claude_code: "Claude Code", codex: "Codex", antigravity: "Antigravity" }
type Agent = keyof typeof names
type Row = { id: Agent; cli: string | null; acp: string | null; target: string | null }
type Inventory = { codeg: string | null; agents: Row[] }
type Job = { agent: Agent; target: string; running: boolean; error?: string }

function older(current: string, target: string) {
  const a = current.split(".").map(Number)
  const b = target.split(".").map(Number)
  const i = a.findIndex((n, i) => n !== b[i])
  return i >= 0 && a[i] < b[i]
}

function Software({ hall, name, revision }: { hall: Hall; name: string; revision: number }) {
  const status = useLoad(() => call<Job | null>(hall, "cross", "acp_update_status"), [hall, revision])
  const [sending, send] = useState(false)
  const [error, fail] = useState<string | null>(null)
  const job = status.data
  const running = !!job?.running
  usePollWhile(running, status.reload, 3000)
  const inventory = useLoad(async () => {
    const data = await call<Inventory>(hall, "cross", "software_versions")
    return { ...data, time: new Date().toLocaleTimeString() }
  }, [hall, revision, running])
  const data = inventory.data

  async function upgrade(row: Row) {
    if (!window.confirm(`在${name}升级 ${names[row.id]} ACP（${row.acp} → ${row.target}）？请先确认没有正在使用该适配器的任务。`)) return
    fail(null)
    send(true)
    try {
      await call(hall, "cross", "acp_update", { agent: row.id, current: row.acp, target: row.target })
    } catch {
      fail("未确认升级请求，请刷新查看本堂状态。")
    } finally {
      send(false)
      status.reload()
      inventory.reload()
    }
  }
  if (inventory.error) return <Err text="无法读取版本，请检查本堂连接及一堂服务版本。" />
  if (!data) return <p className="sub" role="status">正在核对本机版本…</p>
  return <>
    <div className="version-summary"><strong>Codeg {data.codeg ?? "未检测到"}</strong><small>核对于 {data.time}</small></div>
    <Table head={["工具", "CLI", "ACP", "配套 ACP", "状态"]}>
      {data.agents.map(row => <tr key={row.id}>
        <td>{names[row.id]}</td><td>{row.cli ?? "未知"}</td><td>{row.acp ?? "未知"}</td><td>{row.target ?? "未知"}</td>
        <td>{running && job?.agent === row.id ? <Badge tone="info">升级中</Badge>
          : !row.acp || !row.target ? <Badge>未核实</Badge>
          : row.acp === row.target ? <Badge tone="ok">已匹配</Badge>
          : older(row.acp, row.target) ? <button className="sm primary" disabled={sending || running || !!status.error}
              aria-label={`升级${name}的 ${names[row.id]} ACP`} onClick={() => upgrade(row)}><ArrowUpCircle size={14} />升级</button>
          : <Badge tone="warn">高于配套版</Badge>}</td>
      </tr>)}
    </Table>
    <Err text={error ?? (status.error ? "无法查询升级状态，请刷新。" : null)} />
    {!status.error && job && <p className="sub" role="status">{names[job.agent]} ACP {job.target} · {running ? "安装中，可离开此页" : job.error ?? "上次升级已核验"}</p>}
  </>
}

export function Versions() {
  const directory = useLoad(branches, [])
  const [revision, refresh] = useState(0)
  usePollWhile(true, directory.reload, 15000)
  const data = directory.data
  const halls = data ? [
    ...(data.self ? [{ name: data.self.name, hallId: null, online: true }] : []),
    ...data.branches.filter(b => b.enabled),
  ] : []
  return <Page title="版本管理" desc="CLI 显示本机命令行工具的版本。ACP 与各堂 Codeg 的配套版本比较，可逐项升级。">
    <Err text={directory.error} />
    {data && <Releases sites={halls} hq={data.self?.role === "hq"} revision={revision} refresh={() => refresh(n => n+1)} />}
    {!directory.error && data && <Card title={`${halls.filter(h => h.online).length} / ${halls.length} 堂在线`}
      desc="刷新可重新核对版本。升级 ACP 不会更新独立 CLI 或重启 Codeg。"
      actions={<Refresh onClick={() => { directory.reload(); refresh(n => n + 1) }} />}>
      <div className="map-halls hall-profiles version-grid">{halls.map(h => {
        const [tone] = profile(h.name, h.hallId === null && data.self?.role === "hq")
        return <section key={h.hallId ?? "@local"} data-tone={tone}>
          <h3><Monitor size={18} aria-hidden="true" />{h.name}<Badge tone={h.online ? "ok" : "neutral"}>{h.online ? "在线" : "离线"}</Badge></h3>
          {h.online ? <Software name={h.name} hall={h.hallId === null ? null : h.name} revision={revision} />
            : <p className="sub">本堂离线，恢复连接后自动核对。</p>}
        </section>
      })}</div>
    </Card>}
  </Page>
}
