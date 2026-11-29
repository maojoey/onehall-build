import { useState } from "react"
import { call, type Hall } from "./api"
import { Act, Badge, Card, Empty, engineLabel, Err, Field, Page, roleLabel, Table, useLoad } from "./ui"

type Member = {
  memberId: string
  name: string
  role: string
  engine: string
  cwd: string
  enabled: boolean
  revision: number
}

export function Members({ hall }: { hall: Hall }) {
  const { data, error, reload } = useLoad(
    () => call<Member[]>(hall, "api", "hall_list_members"),
    [hall]
  )
  const [f, setF] = useState({
    name: "",
    role: "worker",
    cwd: "",
    engine: "claude_code",
  })
  return (
    <Page title="成员" desc="这个堂里能干活的智能体。">
      <Card flush>
        <Err text={error} />
        {data?.length === 0 ? (
          <Empty text="还没有成员，在下面登记第一个。" />
        ) : (
          data && (
            <Table head={["名称", "角色", "引擎", "目录", ""]}>
              {data.map((m) => (
                <tr key={m.memberId}>
                  <td>
                    <strong>{m.name}</strong>
                    {!m.enabled && (
                      <>
                        {" "}
                        <Badge>已停用</Badge>
                      </>
                    )}
                  </td>
                  <td>
                    <Badge tone={m.role === "head" ? "info" : "neutral"}>
                      {roleLabel(m.role)}
                    </Badge>
                  </td>
                  <td>{engineLabel(m.engine)}</td>
                  <td className="path">{m.cwd}</td>
                  <td className="actions">
                    <Act
                      small
                      label={m.enabled ? "停用" : "启用"}
                      run={() =>
                        call(hall, "api", "hall_set_member_enabled", {
                          memberId: m.memberId,
                          enabled: !m.enabled,
                        })
                      }
                      done={reload}
                    />
                  </td>
                </tr>
              ))}
            </Table>
          )
        )}
      </Card>
      <Card title="登记成员" desc="给这个堂加一个智能体，指定它干活的目录。">
        <div className="form">
          <Field label="名称">
            <input
              value={f.name}
              onChange={(e) => setF({ ...f, name: e.target.value })}
            />
          </Field>
          <Field label="角色">
            <input
              value={f.role}
              onChange={(e) => setF({ ...f, role: e.target.value })}
            />
          </Field>
          <Field label="引擎">
            <select
              value={f.engine}
              onChange={(e) => setF({ ...f, engine: e.target.value })}
            >
              <option value="claude_code">Claude Code</option>
              <option value="codex">Codex</option>
            </select>
          </Field>
          <Field label="工作目录" hint="绝对路径" full>
            <input
              placeholder="~/project"
              value={f.cwd}
              onChange={(e) => setF({ ...f, cwd: e.target.value })}
            />
          </Field>
        </div>
        <div className="form-actions">
          <Act
            primary
            label="登记"
            disabled={!f.name || !f.cwd}
            run={() => call(hall, "api", "hall_register_member", { draft: f })}
            done={() => {
              setF({ ...f, name: "", cwd: "" })
              reload()
            }}
          />
        </div>
      </Card>
    </Page>
  )
}
