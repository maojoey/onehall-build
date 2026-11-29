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
  const [edit, setEdit] = useState<Member | null>(null)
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
                    <button className="sm" onClick={() => setEdit(m)}>
                      修改
                    </button>{" "}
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
      {edit && (
        <Card title={`修改成员：${edit.name}`} desc="名称、角色、引擎可以改；工作目录不能改，要换目录请登记新成员。">
          <div className="form">
            <Field label="名称">
              <input value={edit.name} onChange={(e) => setEdit({ ...edit, name: e.target.value })} />
            </Field>
            <Field label="角色">
              <input value={edit.role} onChange={(e) => setEdit({ ...edit, role: e.target.value })} />
            </Field>
            <Field label="引擎">
              <select value={edit.engine} onChange={(e) => setEdit({ ...edit, engine: e.target.value })}>
                <option value="claude_code">Claude Code</option>
                <option value="codex">Codex</option>
              </select>
            </Field>
          </div>
          <div className="form-actions">
            <Act
              primary
              label="保存"
              disabled={!edit.name}
              run={() =>
                call(hall, "api", "hall_update_member", {
                  memberId: edit.memberId,
                  expectedRevision: edit.revision,
                  draft: { name: edit.name, role: edit.role, engine: edit.engine },
                })
              }
              done={() => {
                setEdit(null)
                reload()
              }}
            />
            <button onClick={() => setEdit(null)}>取消</button>
          </div>
        </Card>
      )}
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
