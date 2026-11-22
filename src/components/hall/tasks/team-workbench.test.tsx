import { fireEvent, render, screen } from "@testing-library/react"
import { NextIntlClientProvider } from "next-intl"
import { describe, expect, it, vi } from "vitest"
import messages from "@/i18n/messages/en.json"
const backend = vi.hoisted(() => ({ id: 1 }))
vi.mock("@/contexts/remote-connection-context", () => ({
  useRemoteConnection: () => ({ connection: { id: backend.id } }),
}))
vi.mock("./team-tasks", () => ({
  TeamTasks: () => (
    <input aria-label="project filter fixture" defaultValue="" />
  ),
}))
vi.mock("../branches/local-inbox", () => ({
  LocalBranchInbox: ({ onAccepted }: { onAccepted: () => void }) => (
    <button onClick={onAccepted}>Open accepted request in Tasks</button>
  ),
}))
vi.mock("../mailbox/team-mailbox", () => ({
  TeamMailbox: () => <p>Mailbox fixture</p>,
}))
vi.mock("../branches/peer-dispatch", () => ({
  PeerDispatch: () => <p>Peer fixture</p>,
}))
vi.mock("../branches/intake-rules", () => ({
  IntakeRules: () => <p>Rules fixture</p>,
}))
import { TeamWorkbench } from "./team-workbench"
const page = () => (
  <NextIntlClientProvider locale="en" messages={messages}>
    <TeamWorkbench />
  </NextIntlClientProvider>
)
const openTasks = () => {
  fireEvent.click(screen.getByRole("button", { name: "Advanced" }))
  fireEvent.click(screen.getByRole("button", { name: "Tasks" }))
}
describe("team main workbench", () => {
  it("opens on sending work, with the older team flow behind Advanced", () => {
    backend.id = 1
    render(page())
    expect(screen.getByText("Peer fixture")).toBeVisible()
    expect(screen.queryByRole("button", { name: "Tasks" })).toBeNull()
    fireEvent.click(screen.getByRole("button", { name: "Intake rules" }))
    expect(screen.getByText("Rules fixture")).toBeVisible()
    openTasks()
    expect(screen.getByLabelText("project filter fixture")).toBeVisible()
  })
  it("preserves the mounted task editor when opening Tasks from an accepted request", () => {
    backend.id = 1
    render(page())
    openTasks()
    const editor = screen.getByLabelText("project filter fixture")
    fireEvent.change(editor, { target: { value: "Unsaved task edits" } })
    fireEvent.click(screen.getByRole("button", { name: "Branch requests" }))
    fireEvent.click(
      screen.getByRole("button", { name: "Open accepted request in Tasks" })
    )
    expect(screen.getByLabelText("project filter fixture")).toBe(editor)
    expect(editor).toHaveValue("Unsaved task edits")
    expect(screen.getByRole("status")).toHaveTextContent(/Refresh/)
  })
  it("preserves filters between task and inbox views, and resets them on backend switch", () => {
    backend.id = 1
    const { rerender } = render(page())
    openTasks()
    fireEvent.change(screen.getByLabelText("project filter fixture"), {
      target: { value: "project one" },
    })
    expect(screen.queryByText("Mailbox fixture")).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole("button", { name: "Supervisor inbox" }))
    expect(screen.getByText("Mailbox fixture")).toBeVisible()
    fireEvent.click(screen.getByRole("button", { name: "Tasks" }))
    expect(screen.getByLabelText("project filter fixture")).toHaveValue(
      "project one"
    )
    backend.id = 2
    rerender(page())
    openTasks()
    expect(screen.getByLabelText("project filter fixture")).toHaveValue("")
    expect(screen.queryByText("Mailbox fixture")).not.toBeInTheDocument()
  })
})
