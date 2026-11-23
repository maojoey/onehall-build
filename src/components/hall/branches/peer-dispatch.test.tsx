import { fireEvent, render, screen, waitFor } from "@testing-library/react"
import { expect, it, vi } from "vitest"
import type { PeerClient } from "@/lib/hall/peer"
vi.mock("next-intl", () => ({
  useTranslations: () => (key: string, values?: Record<string, unknown>) =>
    values ? `${key}:${JSON.stringify(values)}` : key,
}))
vi.mock("@/lib/api", () => ({ listAllConversations: vi.fn() }))
vi.mock("@/contexts/remote-connection-context", () => ({
  useRemoteConnection: () => null,
}))
const dialog = vi.hoisted(() => ({ save: vi.fn() }))
vi.mock("@tauri-apps/plugin-dialog", () => dialog)
import { PeerDispatch } from "./peer-dispatch"

const sessions = async () => [
  { id: 1, title: "Plan the launch" },
  { id: 2, title: "Fix the build" },
]

function client(
  status = { enabled: false, sessions: [] as number[] },
  save: ((id: string, path: string) => Promise<unknown>) | null = null
) {
  let current = status
  return {
    branches: vi.fn(async () => [
      { id: "b1", name: "Windows branch", enabled: true, revision: 1 },
    ]),
    saveConnectionFile: save,
    addBranch: vi.fn(async (name: string) => ({
      id: "b2",
      name,
      enabled: true,
      revision: 1,
      pullOnly: true,
    })),
    status: vi.fn(async () => current),
    enable: vi.fn(
      async (enabled: boolean) => (current = { ...current, enabled })
    ),
    allowSession: vi.fn(
      async (id: number, allowed: boolean) =>
        (current = {
          ...current,
          sessions: allowed
            ? [...current.sessions, id]
            : current.sessions.filter((n) => n !== id),
        })
    ),
  }
}

it("starts closed and opens only what the user turns on", async () => {
  const c = client()
  render(
    <PeerDispatch client={c as unknown as PeerClient} sessions={sessions} />
  )
  const box = await screen.findByLabelText(/enable/)
  expect(box).not.toBeChecked()
  expect(screen.getByRole("button", { name: "allow" })).toBeDisabled()
  fireEvent.click(box)
  await waitFor(() => expect(c.enable).toHaveBeenCalledWith(true))
  await waitFor(() => expect(box).toBeChecked())
})

it("allows a chosen session, names it, and can take it back", async () => {
  const c = client({ enabled: true, sessions: [] })
  render(
    <PeerDispatch client={c as unknown as PeerClient} sessions={sessions} />
  )
  await screen.findByText("noSessions")
  fireEvent.change(screen.getByLabelText("pick"), { target: { value: "2" } })
  fireEvent.click(screen.getByRole("button", { name: "allow" }))
  await waitFor(() => expect(c.allowSession).toHaveBeenCalledWith(2, true))
  await screen.findByText("Fix the build")
  fireEvent.click(screen.getByRole("button", { name: "revoke" }))
  await waitFor(() => expect(c.allowSession).toHaveBeenCalledWith(2, false))
  await screen.findByText("noSessions")
})

it("saves a branch's connection file where the user chooses, from the desktop only", async () => {
  const save = vi.fn(async () => ({ branchId: "b1", saved: true }))
  dialog.save.mockResolvedValue("/tmp/Windows-branch.onehall")
  render(
    <PeerDispatch
      client={client(undefined, save) as unknown as PeerClient}
      sessions={sessions}
    />
  )
  fireEvent.click(await screen.findByRole("button", { name: "makeFile" }))
  await waitFor(() =>
    expect(save).toHaveBeenCalledWith("b1", "/tmp/Windows-branch.onehall")
  )
  expect(await screen.findByRole("status")).toHaveTextContent("fileSaved")
})

it("explains that connection files come from the desktop app", async () => {
  render(
    <PeerDispatch
      client={client() as unknown as PeerClient}
      sessions={sessions}
    />
  )
  expect(await screen.findByText("desktopOnly")).toBeInTheDocument()
  expect(await screen.findByRole("button", { name: "makeFile" })).toBeDisabled()
})

it("adds a branch by name and saves its connection file in one step", async () => {
  const save = vi.fn(async () => ({ branchId: "b2", saved: true }))
  dialog.save.mockResolvedValue("/tmp/Intel.onehall")
  const c = client(undefined, save)
  render(
    <PeerDispatch client={c as unknown as PeerClient} sessions={sessions} />
  )
  const add = await screen.findByRole("button", { name: "newBranch" })
  expect(add).toBeDisabled()
  fireEvent.change(screen.getByLabelText("newBranchName"), {
    target: { value: " Intel " },
  })
  fireEvent.click(add)
  await waitFor(() => expect(c.addBranch).toHaveBeenCalledWith("Intel"))
  await waitFor(() =>
    expect(save).toHaveBeenCalledWith("b2", "/tmp/Intel.onehall")
  )
  expect(await screen.findByText("Intel")).toBeInTheDocument()
  expect(await screen.findByRole("status")).toHaveTextContent("fileSaved")
})
