import { render, screen, within } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { TeamMap } from "./team-map"

afterEach(() => vi.unstubAllGlobals())

it("keeps repeated routes distinct and never queries an offline roster", async () => {
  const calls: string[] = []
  vi.stubGlobal("fetch", vi.fn(async (path: string, init: RequestInit) => {
    const body = JSON.parse(String(init.body ?? "{}"))
    calls.push(path + " " + (body.hall ?? ""))
    const result = path.endsWith("/halls") ? [
      { name: "总堂", self: true }, { name: "分堂", hallId: "b", online: false },
    ] : path.endsWith("/primary_assistant") ? { name: "测试主助手" } : path.endsWith("/members") ? [{ memberId: "m1", name: "成员甲", activity: "idle" }]
      : path.endsWith("/outbox") ? ["r1", "r2"].map(requestId => ({
        requestId, originMember: "成员甲", targetHall: "分堂", targetMember: "成员乙", title: "检查", status: "done",
      })) : path.endsWith("/branches") ? { self: { name: "总堂", role: "hq" }, branches: [] }
      : { name: "总堂" }
    return new Response(JSON.stringify(result))
  }))
  render(<TeamMap hall={null} />)
  expect(await screen.findByText("空闲")).toBeInTheDocument()
  expect(await screen.findByText("测试主助手")).toBeInTheDocument()
  expect(screen.getByText("默认接单：未配置接单助手")).toBeInTheDocument()
  expect(screen.getByText("离线")).toBeInTheDocument()
  const edges = await screen.findAllByRole("button", { name: /检查/ })
  expect(edges).toHaveLength(2)
  await userEvent.click(edges[1])
  expect(await screen.findByText(/检查 · r2/)).toBeInTheDocument()
  expect(within(edges[1]).getByText("分堂 / 成员乙")).toBeInTheDocument()
  expect(screen.getByText("发起会话 未记录")).toBeInTheDocument()
  expect(calls.some(c => c.endsWith("members 分堂"))).toBe(false)
})

it("keeps a restricted branch's ledger and members out of the view", async () => {
  vi.stubGlobal("fetch", vi.fn(async (path: string) => {
    if (!path.startsWith("/_hall/b/limited/")) throw Error("unexpected hall")
    return new Response(JSON.stringify({ message: "无权查看" }), { status: 403 })
  }))
  render(<TeamMap hall="limited" />)
  expect((await screen.findAllByText("无权查看")).length).toBeGreaterThan(0)
  expect(screen.queryByRole("button", { pressed: false })).not.toBeInTheDocument()
  expect(screen.queryByText("空闲")).not.toBeInTheDocument()
})
