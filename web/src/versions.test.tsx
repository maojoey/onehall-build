import { render, screen, waitFor } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { Versions } from "./versions"

afterEach(() => vi.unstubAllGlobals())

function fixture() {
  const calls: string[] = []
  let started = false
  const requests: unknown[] = []
  vi.stubGlobal("fetch", vi.fn(async (path: string, init: RequestInit) => {
    calls.push(path)
    if (path.endsWith("/branches")) return Response.json({
      self: { name: "总堂", role: "hq" },
      branches: [{ name: "Win", hallId: "w", enabled: true, online: true }, { name: "Mac", hallId: "m", enabled: true, online: false }],
    })
    if (path.endsWith("/acp_update_status")) return Response.json(started && path.includes("/Win/")
      ? { agent: "codex", target: "2.15.0", running: true } : null)
    if (path.endsWith("/acp_update")) {
      requests.push(JSON.parse(String(init.body)))
      started = true
      return Response.json({ running: true })
    }
    return Response.json({
      codeg: "0.55.0",
      agents: [
        { id: "claude_code", cli: "2.1.348", acp: "0.117.1", target: "0.117.1" },
        { id: "codex", cli: "0.178.0", acp: path.includes("/Win/") ? "2.9.0" : "2.16.0", target: "2.15.0" },
        { id: "antigravity", cli: null, acp: null, target: "1.5.31" },
      ],
    })
  }))
  return { calls, requests }
}

it("compares versions numerically and skips offline halls", async () => {
  const { calls } = fixture()
  render(<Versions />)
  expect(await screen.findAllByText("Codeg 0.55.0")).toHaveLength(2)
  expect(screen.getAllByText("0.178.0")).toHaveLength(2)
  expect(screen.getAllByText("已匹配")).toHaveLength(2)
  expect(screen.getByText("高于配套版")).toBeVisible()
  expect(screen.getAllByText("未核实")).toHaveLength(2)
  expect(screen.getAllByRole("button", { name: /^升级/ })).toHaveLength(1)
  expect(calls.some(path => path.includes("/Mac/"))).toBe(false)
  await userEvent.click(screen.getByText("刷新"))
  await waitFor(() => expect(calls.filter(p => p.endsWith("/software_versions"))).toHaveLength(4))
})

it("confirms a specific hall and adapter and suppresses repeat clicks", async () => {
  const { calls, requests } = fixture()
  vi.stubGlobal("confirm", vi.fn().mockReturnValueOnce(false).mockReturnValueOnce(true))
  render(<Versions />)
  const button = await screen.findByRole("button", { name: "升级Win的 Codex ACP" })
  await userEvent.click(button)
  expect(requests).toHaveLength(0)
  await userEvent.click(button)
  expect(await screen.findByText("升级中")).toBeVisible()
  expect(screen.queryByRole("button", { name: /^升级/ })).toBeNull()
  expect(requests).toEqual([{ agent: "codex", current: "2.9.0", target: "2.15.0" }])
  expect(calls).toContain("/_hall/b/Win/cross/acp_update")
})

it("keeps failed installation feedback separate from a compatible version", async () => {
  vi.stubGlobal("fetch", vi.fn(async (path: string) => {
    if (path.endsWith("/branches")) return Response.json({ self: { name: "总堂", role: "hq" }, branches: [] })
    if (path.endsWith("/acp_update_status")) return Response.json({
      agent: "codex", target: "2.15.0", running: false, error: "安装后未检测到配套版本，请在 Codeg 中检查。",
    })
    return Response.json({ codeg: "0.55.0", agents: [{ id: "codex", cli: "0.178.0", acp: "2.13.0", target: "2.15.0" }] })
  }))
  render(<Versions />)
  expect(await screen.findByText(/安装后未检测到配套版本/)).toBeVisible()
  expect(screen.queryByText("已匹配")).toBeNull()
})
