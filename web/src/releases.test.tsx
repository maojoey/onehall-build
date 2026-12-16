import { render, screen, waitFor } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { Releases } from "./releases"

afterEach(() => vi.unstubAllGlobals())

function fixture(mismatch = false, offline = false) {
  const sites = ["HQ", "A", "B", "C"].map((name, i) => ({
    hallId: i ? name : null, name, online: !(offline && i === 3),
  }))
  const starts: { path: string; body: unknown }[] = []
  vi.stubGlobal("fetch", vi.fn(async (path: string, init: RequestInit) => {
    const name = path.split("/b/")[1]?.split("/")[0] ?? "HQ"
    if (path.endsWith("/release_plan")) return Response.json({
      name, id: name, digest: name, before: { codeg: "0.55.0", codex: "0.1.0" },
      target: { codeg: mismatch && name === "B" ? "0.57.0" : "0.56.0", codex: "0.2.0" },
    })
    if (path.endsWith("/release_start")) starts.push({ path, body: JSON.parse(String(init.body)) })
    return Response.json(null)
  }))
  render(<Releases sites={sites} hq revision={0} refresh={() => {}} />)
  return starts
}

it("confirms the four targets and submits one coordinator job", async () => {
  const starts = fixture()
  const confirm = vi.fn().mockReturnValueOnce(false).mockReturnValueOnce(true)
  vi.stubGlobal("confirm", confirm)
  const fleet = screen.getByText("四堂一键升级")
  await waitFor(() => expect(fleet).toBeEnabled())
  await userEvent.click(fleet)
  expect(starts).toHaveLength(0)
  await userEvent.click(fleet)
  expect(confirm.mock.calls[1][0]).toContain("B · Codeg 0.55.0 → 0.56.0")
  expect(starts).toMatchObject([{ path: "/_hall/cross/release_start", body: {
    fleet: true, only: "all", plans: [{id:"HQ"},{id:"A"},{id:"B"},{id:"C"}],
  } }])
})

it("blocks inconsistent fleet targets but allows a selected branch CLI", async () => {
  const starts = fixture(true)
  vi.stubGlobal("confirm", () => true)
  expect(await screen.findByText("各堂目标版本不一致")).toBeVisible()
  expect(screen.getByText("四堂一键升级")).toBeDisabled()
  await userEvent.click(screen.getAllByText(/Codex CLI 0.1.0/)[1])
  expect(starts).toEqual([{path:"/_hall/b/A/cross/release_start", body:{
    fleet:false,only:"codex",plans:[{id:"A",name:"A",digest:"A",before:{codex:"0.1.0"},target:{codex:"0.2.0"}}],
  }}])
})

it("disables a fleet upgrade when one branch is away", async () => {
  fixture(false,true)
  expect(await screen.findByText("离线")).toBeVisible()
  expect(screen.getByText("四堂一键升级")).toBeDisabled()
})
