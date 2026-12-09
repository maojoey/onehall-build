import { useState, type DragEvent } from "react"
import { call, type Hall } from "./api"
import { Act, Card, Empty, Err, Field, Page, Refresh, useLoad } from "./ui"

type Project = { id: number; name: string; alias?: string; path: string }
type Member = { memberId: string; name: string; projectId: number | null; revision: number; enabled: boolean }
type Preset = { uid: string; name: string; engine: string }
type Selection = { kind: "member" | "preset"; id: string }
const dragType = "application/x-onehall-project-item"

function ProjectBoard({ hall, hallId, project, members, presets, reload }: {
  hall: Hall; hallId: string; project: Project; members: Member[]; presets: Preset[]; reload: () => void
}) {
  const layoutKey = JSON.stringify(["onehall:project-layout", hallId, project.id])
  const [order, setOrder] = useState<string[]>(() => {
    try {
      const value: unknown = JSON.parse(localStorage.getItem(layoutKey) ?? "[]")
      return Array.isArray(value) ? value.filter((v): v is string => typeof v === "string") : []
    } catch { return [] }
  })
  const [selection, select] = useState<Selection | null>(null)
  const [name, setName] = useState("")
  const [cwd, setCwd] = useState("")
  const [error, setError] = useState<string | null>(null)
  const attached = members.filter(m => m.projectId === project.id)
  const rank = (id: string) => order.includes(id) ? order.indexOf(id) : Infinity
  attached.sort((a, b) => rank(a.memberId) - rank(b.memberId))
  const available = members.filter(m => m.projectId == null)
  const member = selection?.kind === "member" && available.find(m => m.memberId === selection.id)
  const preset = selection?.kind === "preset" && presets.find(p => p.uid === selection.id)
  function choose(item: Selection) {
    select(item); setError(null); setName(presets.find(p => p.uid === item.id)?.name ?? ""); setCwd("")
  }
  function draggable(item: Selection) {
    return (e: DragEvent) => { e.dataTransfer.setData(dragType, JSON.stringify(item)); e.dataTransfer.effectAllowed = "copy" }
  }
  function drop(e: DragEvent) {
    e.preventDefault()
    try {
      const v = JSON.parse(e.dataTransfer.getData(dragType))
      if (v.kind === "member" && available.some(m => m.memberId === v.id) ||
          v.kind === "preset" && presets.some(p => p.uid === v.id)) choose(v)
    } catch { /* Other applications may drop plain text. */ }
  }
  function move(index: number, delta: number) {
    const ids = attached.map(m => m.memberId)
    ;[ids[index], ids[index + delta]] = [ids[index + delta], ids[index]]
    try { localStorage.setItem(layoutKey, JSON.stringify(ids)); setOrder(ids); setError(null) }
    catch { setError("当前浏览器无法保存画布布局。") }
  }
  return <>
    <Card title={project.alias || project.name} desc={project.path}>
      <div className="project-drop" onDrop={drop} onDragOver={e => { if (e.dataTransfer.types.includes(dragType)) e.preventDefault() }}>
        {attached.length === 0 && <Empty text="将成员或助手预设拖到这里，也可以点选下方条目。" />}
        <ol className="project-cards">{attached.map((m, i) => <li key={m.memberId}><strong>{m.name}</strong> · {m.enabled ? "已启用" : "已停用"}
          <div className="row"><button disabled={i === 0} onClick={() => move(i, -1)}>前移</button>
            <button disabled={i === attached.length - 1} onClick={() => move(i, 1)}>后移</button></div></li>)}</ol>
      </div><Err text={error} />
    </Card>
    <Card title="可加入的成员"><div className="row">{available.map(m => <button key={m.memberId} draggable onDragStart={draggable({kind:"member", id:m.memberId})}
      onClick={() => choose({kind:"member", id:m.memberId})}>{m.name}</button>)}{!available.length && <Empty text="没有尚未绑定项目的成员。" />}</div></Card>
    <Card title="从助手预设创建"><div className="row">{presets.map(p => <button key={p.uid} draggable onDragStart={draggable({kind:"preset", id:p.uid})}
      onClick={() => choose({kind:"preset", id:p.uid})}>{p.name}</button>)}{!presets.length && <Empty text="本堂没有已启用的兼容预设。" />}</div></Card>
    {(member || preset) && <Card title={member ? "确认关联成员" : "确认创建成员"}>
      <p>{member ? member.name : preset && preset.name} → {project.alias || project.name}</p>
      {preset && <><Field label="成员名称"><input aria-label="成员名称" value={name} onChange={e => setName(e.target.value)} /></Field>
        <Field label="本机已有的独立工作目录"><input aria-label="本机已有的独立工作目录" value={cwd} onChange={e => setCwd(e.target.value)} /></Field>
        <p>{preset.engine} · 新成员初始停用</p></>}
      <div className="row"><Act label={member ? "确认关联" : "确认创建"} disabled={!!preset && !(name.trim() && cwd.trim())}
        run={() => member ? call(hall, "api", "hall_attach_member_project", { memberId: member.memberId, expectedRevision: member.revision, projectId: project.id })
          : call(hall, "api", "hall_register_member", { draft: { name, role: "worker", cwd, assistantUid: selection!.id, projectId: project.id } })}
        done={() => { select(null); reload() }} /><button onClick={() => select(null)}>取消</button></div>
    </Card>}
  </>
}

export function Projects({ hall }: { hall: Hall }) {
  const [id, select] = useState<number | null>(null)
  const data = useLoad(async () => {
    const [identity, projects, members, presets] = await Promise.all([
      call<{hallId:string}>(hall, "cross", "identity"), call<Project[]>(hall, "api", "hall_list_member_projects"),
      call<Member[]>(hall, "api", "hall_list_members"), call<Preset[]>(hall, "api", "hall_project_presets"),
    ])
    return { identity, projects, members, presets }
  }, [hall])
  const project = data.data?.projects.find(p => p.id === id) ?? data.data?.projects[0]
  return <Page title="项目成员画布" desc="选择本堂项目，关联已有成员或用预设登记新成员。">
    <Err text={data.error} /><Refresh onClick={data.reload} />
    {!data.error && data.data && (project ? <>
      <Field label="项目"><select aria-label="项目" value={project.id} onChange={e => select(Number(e.target.value))}>{data.data.projects.map(p =>
        <option value={p.id} key={p.id}>{p.alias || p.name}</option>)}</select></Field>
      <ProjectBoard key={JSON.stringify([data.data.identity.hallId,project.id])} hall={hall} hallId={data.data.identity.hallId} project={project}
        members={data.data.members} presets={data.data.presets} reload={data.reload} /></> : <Empty text="本堂没有可用的项目。" />)}
  </Page>
}
