import { fireEvent, render, screen, waitFor } from "@testing-library/react"
import { expect, it, vi } from "vitest"
import type { LocalIntakeClient } from "@/lib/hall/intake-rules"
import { suggestWorkspaceName } from "@/lib/hall/intake-rules"
vi.mock("next-intl", () => ({ useTranslations: () => (key: string) => key }))
const dialog = vi.hoisted(() => ({ open: vi.fn() }))
vi.mock("@tauri-apps/plugin-dialog", () => dialog)
import { IntakeRules } from "./intake-rules"

const sender = { issuerId: "hq", name: "HQ", enabled: true, revision: 1 }
const members = [
  { memberId: "m1", name: "Notes", enabled: true },
  { memberId: "m2", name: "审查员", enabled: true },
]

it("explains that rules belong to the branch's local desktop", () => {
  render(<IntakeRules client={null} />)
  expect(screen.getByText("localOnly")).toBeInTheDocument()
})

it("creates a read-only rule with auto start by default", async () => {
  const c = {
    overview: vi
      .fn()
      .mockResolvedValue({ grants: [], runs: [], senders: [sender] }),
    members: vi.fn().mockResolvedValue(members),
    sources: vi.fn().mockResolvedValue([]),
    save: vi.fn().mockResolvedValue({}),
  }
  render(<IntakeRules client={c as unknown as LocalIntakeClient} />)
  await screen.findByText("noRule")
  fireEvent.click(screen.getByLabelText("Notes"))
  fireEvent.click(screen.getByRole("button", { name: "save" }))
  await waitFor(() => expect(c.save).toHaveBeenCalledTimes(1))
  expect(c.save.mock.calls[0][0]).toEqual({
    issuerId: "hq",
    expectedRevision: 0,
    tier: "read_only",
    autoStart: true,
    rules: "",
    maxRunning: 2,
    enabled: true,
    readOwnerSessions: false,
    workspaces: [{ memberId: "m1", name: "Notes" }],
  })
})

it("edits an existing rule at its revision and warns before allowing everything", async () => {
  const c = {
    overview: vi.fn().mockResolvedValue({
      grants: [
        {
          grantId: "g",
          issuerId: "hq",
          issuerName: "HQ",
          tier: "workspace",
          autoStart: true,
          rules: "Stay here.",
          maxRunning: 2,
          enabled: true,
          revision: 4,
          workspaces: [{ memberId: "m1", name: "notes" }],
        },
      ],
      runs: [
        {
          issuerId: "hq",
          dispatchId: "d",
          title: "Sum",
          grantRevision: 4,
          tier: "workspace",
          taskId: null,
          state: "rejected",
          reason: "The requested workspace is not in the intake rule",
          updatedAt: "now",
        },
      ],
      senders: [sender],
    }),
    members: vi.fn().mockResolvedValue(members),
    sources: vi.fn().mockResolvedValue([]),
    save: vi.fn().mockResolvedValue({}),
  }
  render(<IntakeRules client={c as unknown as LocalIntakeClient} />)
  await screen.findByText(/not in the intake rule/)
  expect(screen.queryByRole("note")).not.toBeInTheDocument()
  fireEvent.click(screen.getByLabelText(/tiers\.all\.name/))
  expect(screen.getByRole("note")).toHaveTextContent("allWarning")
  fireEvent.click(screen.getByRole("button", { name: "save" }))
  await waitFor(() => expect(c.save).toHaveBeenCalledTimes(1))
  expect(c.save.mock.calls[0][0]).toMatchObject({
    expectedRevision: 4,
    tier: "all",
    rules: "Stay here.",
    workspaces: [{ memberId: "m1", name: "notes" }],
  })
})

it("blocks saving a workspace name the branch would refuse", async () => {
  const c = {
    overview: vi
      .fn()
      .mockResolvedValue({ grants: [], runs: [], senders: [sender] }),
    members: vi.fn().mockResolvedValue(members),
    sources: vi.fn().mockResolvedValue([]),
    save: vi.fn(),
  }
  render(<IntakeRules client={c as unknown as LocalIntakeClient} />)
  await screen.findByText("noRule")
  fireEvent.click(screen.getByLabelText("Notes"))
  fireEvent.change(screen.getByLabelText("workspaceName"), {
    target: { value: "has space" },
  })
  expect(screen.getByText("nameRule")).toBeInTheDocument()
  expect(screen.getByRole("button", { name: "save" })).toBeDisabled()
})

it("suggests ASCII workspace names, falling back to the member id", () => {
  expect(suggestWorkspaceName("Code Review", "abcdef1234")).toBe("Code-Review")
  expect(suggestWorkspaceName("审查员", "abcdef1234")).toBe("ws-abcdef12")
})

it("saves whether the sender may read this computer's own sessions", async () => {
  const c = {
    overview: vi.fn().mockResolvedValue({
      grants: [
        {
          grantId: "g",
          issuerId: "hq",
          issuerName: "HQ",
          tier: "read_only",
          autoStart: true,
          rules: "",
          maxRunning: 2,
          enabled: true,
          revision: 2,
          readOwnerSessions: false,
          workspaces: [{ memberId: "m1", name: "notes" }],
        },
      ],
      runs: [],
      senders: [sender],
    }),
    members: vi.fn().mockResolvedValue(members),
    sources: vi.fn().mockResolvedValue([]),
    save: vi.fn().mockResolvedValue({}),
  }
  render(<IntakeRules client={c as unknown as LocalIntakeClient} />)
  const box = await screen.findByLabelText(/readOwner/)
  expect(box).not.toBeChecked()
  fireEvent.click(box)
  fireEvent.click(screen.getByRole("button", { name: "save" }))
  await waitFor(() => expect(c.save).toHaveBeenCalledTimes(1))
  expect(c.save.mock.calls[0][0]).toMatchObject({
    expectedRevision: 2,
    readOwnerSessions: true,
  })
})

it("connects to a new headquarters from the file it saved", async () => {
  const c = {
    overview: vi.fn().mockResolvedValue({ grants: [], runs: [], senders: [] }),
    members: vi.fn().mockResolvedValue(members),
    save: vi.fn(),
    sources: vi.fn().mockResolvedValue([]),
    trustHeadquarters: vi.fn().mockResolvedValue({ issuerId: "new-hq" }),
    connect: vi.fn().mockResolvedValue({}),
  }
  dialog.open.mockResolvedValue("/Users/me/Downloads/branch.onehall")
  render(<IntakeRules client={c as unknown as LocalIntakeClient} />)
  const choose = await screen.findByRole("button", { name: "connectChoose" })
  expect(choose).toBeDisabled()
  fireEvent.change(screen.getByLabelText("connectName"), {
    target: { value: "HQ" },
  })
  fireEvent.change(screen.getByLabelText("connectAddress"), {
    target: { value: "http://100.64.0.1:7420" },
  })
  // Plain http waits for an explicit yes.
  expect(choose).toBeDisabled()
  fireEvent.click(screen.getByLabelText("connectPlainHttp"))
  fireEvent.click(choose)
  await waitFor(() => expect(c.connect).toHaveBeenCalledTimes(1))
  expect(c.trustHeadquarters).toHaveBeenCalledWith("HQ")
  expect(c.connect.mock.calls[0][0]).toEqual({
    issuerId: "new-hq",
    baseUrl: "http://100.64.0.1:7420",
    path: "/Users/me/Downloads/branch.onehall",
    acknowledgeTrustedTransport: true,
  })
  expect(await screen.findByText("connectDone")).toBeInTheDocument()
})
