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

it("keeps the four rosters on a local Windows gateway without treating peers as its registered branches", async () => {
  const peers = [
    { name: "示例甲堂 · Win", self: true },
    { name: "示例总堂", alias: "@hq", role: "hq" },
    { name: "示例乙堂 · MacPro", hallId: "mac" },
    { name: "示例丙堂 · IntelMac", hallId: "intel" },
  ]
  const targets: Array<string | null> = []
  vi.stubGlobal("fetch", vi.fn(async (path: string, init: RequestInit) => {
    const body = JSON.parse(String(init.body ?? "{}"))
    if (path.endsWith("/branches")) return Response.json({ self: { name: peers[0].name, role: "branch" }, branches: [] })
    if (path.endsWith("/halls")) return Response.json(peers)
    if (path.endsWith("/primary_assistant")) {
      targets.push(body.branch)
      return body.branch === null ? Response.json({ name: "测试助手 · Windows" })
        : Response.json({ message: "没有这个分堂" }, { status: 404 })
    }
    if (path.endsWith("/members")) return Response.json([{ memberId: "m", name: body.hall + " 接单", isDefault: true }])
    return Response.json([])
  }))
  render(<TeamMap hall={null} />)
  expect(await screen.findByText("测试助手 · Windows")).toBeVisible()
  expect(await screen.findAllByText(/默认接单：/)).toHaveLength(4)
  expect(screen.getByText("默认接单：@hq 接单")).toBeVisible()
  expect(targets).toEqual([null])
  expect(screen.queryByText("没有这个分堂")).toBeNull()
  expect(screen.getAllByText("请在总堂管理页查看")).toHaveLength(3)
})

it("uses the HQ local route and registered peers when viewing Win through HQ", async () => {
  const targets: Array<string | null> = []
  const branches = ["Win", "MacPro", "IntelMac"].map(name => ({ name, hallId: name, enabled: true, online: true }))
  vi.stubGlobal("fetch", vi.fn(async (path: string, init: RequestInit) => {
    if (path.endsWith("/branches")) return Response.json({ self: { name: "示例总堂", role: "hq" }, branches })
    if (path.endsWith("/halls")) return Response.json([
      { name: "Win", self: true, hallId: "local-id" },
      { name: "示例总堂", alias: "@hq", role: "hq" },
      ...branches.slice(1),
    ])
    if (path.endsWith("/primary_assistant")) {
      const { branch } = JSON.parse(String(init.body))
      targets.push(branch)
      return Response.json({ name: (branch ?? "HQ") + " 主助手" })
    }
    return Response.json([])
  }))
  render(<TeamMap hall="Win" />)
  expect(await screen.findByText("HQ 主助手")).toBeVisible()
  expect(await screen.findByText("IntelMac 主助手")).toBeVisible()
  expect(targets.sort()).toEqual(["IntelMac", "MacPro", "Win", null])
})
