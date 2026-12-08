import { OpenInCodeg } from "./session-link"
import { branches, call, type Hall } from "./api"
import { Card, engineLabel, Err, Refresh, StatusBadge, Time, useLoad, usePollWhile } from "./ui"

export type Out = {
  requestId: string
  originSession?: string | null
  originMember?: string
  parentItem?: string
  cancelRequested?: boolean
  targetHall: string
  targetMember: string | null
  title: string
  status: string
  reason: string
  result: string
  files?: string
  resultFiles?: string
  filesPending?: number
  resultPending?: number
}

type AttemptTrace = {
  attemptId: string
  member: string
  status: string
  session: string | null
  agent: string | null
  sessionModel: string | null
  cancelRequestedAt: string | null
  exitConfirmedAt: string | null
  cancelAckAt: string | null
  output: string | null
}
type ReceivedTrace = { taskId: string | null; status: string; attempts: AttemptTrace[]; issues: { attemptId: string; tool: string; detail: string; createdAt: string }[] }

export function DispatchTrace({ hall, order, close }: { hall: Hall; order: Out; close: () => void }) {
  const trace = useLoad(async () => {
    const directory = await branches()
    const identity = await call<{ name: string }>(hall, "cross", "identity")
    const target = order.targetHall === "@hq" && directory.self?.role === "hq" ? directory.self.name : order.targetHall
    let receiver: Hall = hall
    if (target !== identity.name) {
      if (target === directory.self?.name) receiver = null
      else {
        const peer = directory.branches.find(b => b.name === target && b.enabled)
        if (!peer?.online) throw new Error("当前入口无法连接接单堂，发送端回执仍可查看。")
        receiver = peer.name
      }
    }
    const result = await call<ReceivedTrace>(receiver, "cross", "received_trace", { requestId: order.requestId, originHall: identity.name })
    return { ...result, receiver }
  }, [hall, order.requestId, order.status])
  // The sender can receive its stop receipt before the worker has finished exiting.
  usePollWhile(!trace.error && !!trace.data?.attempts.some(a =>
    ["running", "cancel_requested", "awaiting_permission"].includes(a.status)
  ), trace.reload, 5000)
  return <Card title="派单详情" actions={<div className="row"><Refresh onClick={trace.reload} /><button onClick={close}>关闭</button></div>}>
    <p>{order.title} · {order.requestId}</p>
    <p>发起者 {order.originMember ?? "未记录"} · 派给 {order.targetHall} / {order.targetMember || "堂主"}</p>
    <p>发起会话 {order.originSession ?? "未记录"}</p>
    {order.originSession && <OpenInCodeg hall={hall} sessionId={order.originSession} label="打开发起会话" />}
    {order.parentItem && <p>上游队列项 {order.parentItem}</p>}
    {order.cancelRequested && <p>发送端已请求叫停</p>}
    <p>发送端状态 <StatusBadge status={order.status} /></p>
    {order.reason && <p>{order.reason}</p>}
    {order.result && <><h3>发送端回执</h3><pre>{order.result}</pre></>}
    <Err text={trace.error} />
    {trace.data && <><p>接单堂状态 <StatusBadge status={trace.data.status} /> · 任务 {trace.data.taskId ?? "尚未关联"}</p>
      {trace.data.issues.map(i => <p key={i.attemptId + i.tool + i.createdAt}>{i.tool} · {i.detail} · <Time at={i.createdAt} /></p>)}
      {trace.data.attempts.map(a => <div key={a.attemptId}>
        <h3>{a.member} · <StatusBadge status={a.status} /></h3>
        <p>执行尝试 {a.attemptId}</p>
        <p>执行会话 {a.session ?? "未记录"} · 引擎 {a.agent ? engineLabel(a.agent) : "未记录"} · 会话记录的模型 {a.sessionModel || "未记录"}</p>
        {a.session && a.agent && <OpenInCodeg hall={trace.data!.receiver} agent={a.agent} sessionId={a.session} running={!a.exitConfirmedAt} label="打开执行会话" />}
        {a.cancelRequestedAt && <p>执行端收到取消请求 <Time at={a.cancelRequestedAt} /></p>}
        {a.cancelAckAt && <p>执行端确认取消 <Time at={a.cancelAckAt} /></p>}
        {a.exitConfirmedAt && <p>执行进程已退出 <Time at={a.exitConfirmedAt} /></p>}
        {a.output && <><h3>执行结果</h3><pre>{a.output}</pre></>}
      </div>)}
    </>}
  </Card>
}
