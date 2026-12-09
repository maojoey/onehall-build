import { fireEvent, render, screen } from "@testing-library/react"
import userEvent from "@testing-library/user-event"
import { Projects } from "./projects"

afterEach(() => { vi.unstubAllGlobals(); localStorage.clear() })

it("previews a preset and keeps a cancelled drop out of the registry", async () => {
  const writes: unknown[] = []
  vi.stubGlobal("fetch", async (url: string, init: RequestInit) => {
    const cmd = url.split("/").pop()
    const result = cmd === "identity" ? {hallId:"alpha"}
      : cmd === "hall_list_member_projects" ? [{id:1,name:"甲",path:"/a"},{id:2,name:"乙",path:"/b"}]
      : cmd === "hall_project_presets" ? [{uid:"template",name:"助手甲",engine:"codex"}]
      : cmd === "hall_list_members" ? [{memberId:"member",name:"成员甲",revision:3,projectId:null}]
      : (writes.push(JSON.parse(String(init.body))), {})
    return new Response(JSON.stringify(result))
  })
  render(<Projects hall={null} />)
  await screen.findByRole("button",{name:"助手甲"})
  const zone = document.querySelector(".project-drop")!
  fireEvent.drop(zone,{dataTransfer:{getData:()=>JSON.stringify({kind:"preset",id:"template"})}})
  expect(screen.getByText("确认创建成员")).toBeInTheDocument()
  await userEvent.click(screen.getByRole("button",{name:"取消"}))
  expect(writes).toEqual([])
  await userEvent.selectOptions(screen.getByLabelText("项目"),"2")
  await userEvent.click(screen.getByRole("button",{name:"成员甲"}))
  await userEvent.click(screen.getByRole("button",{name:"确认关联"}))
  expect(writes).toEqual([{memberId:"member",expectedRevision:3,projectId:2}])
})
