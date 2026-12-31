# RavomIO CLI 机器可读输出 JSON Schema (`v1`)

本文档定义 `mio` CLI 三类机器可读 JSON 输出的结构、单位、状态枚举与兼容演进规则。

## Schema 与样例位置

- `schemas/cli/v1/doctor.schema.json` — `mio doctor --json`
- `schemas/cli/v1/build.schema.json` — `mio build --json`
- `schemas/cli/v1/run-timings.schema.json` — `mio run --timings --json`
- `schemas/cli/v1/examples/` — 成功、失败、可选字段缺失及前向兼容（含新增未知字段）样例

## 通用契约

- 所有报告顶层均包含 `schema_version`（整数，当前为 `1`）、`command` 与 `status`。
- `--json` 模式下，**stdout 仅输出单个 JSON 文档**，禁止混入进度条、ANSI 转义或调试文本；人类可读诊断输出走 stderr。
- 所有耗时字段（`total_ms`、`duration_ms`）单位均为 **毫秒（`ms`）** 的非负整数；未独立测量或超时的阶段省略 `duration_ms`，**绝不补零**。

## 报告类型摘要

| 命令 | Schema | 必填顶层字段 | 关键可选字段 | `status` 枚举 |
| :--- | :--- | :--- | :--- | :--- |
| `mio doctor --json` | `doctor.schema.json` | `schema_version`, `command`, `status`, `healthy`, `checks`, `remedies` | `checks[].remedy` | `"ok"`, `"error"` |
| `mio build --json` | `build.schema.json` | `schema_version`, `command`, `status`, `target`, `profile`, `catcat` | `board`, `artifact`, `stage`, `error` | `"ok"`, `"error"` |
| `mio run --timings --json` | `run-timings.schema.json` | `schema_version`, `command`, `status`, `target`, `profile`, `catcat`, `total_ms`, `phases` | `board`, `first_output_line`, `error`, `phases[].duration_ms`, `phases[].merged_into`, `phases[].note` | `"ok"`, `"timeout"`, `"error"` |

### `phases[].status` 枚举（`run --timings --json`）

- `measured`: 已独立测得耗时，`duration_ms` 为非负整数毫秒。
- `merged`: 无法独立拆分，已合并到 `merged_into` 指定的阶段（不提供 `duration_ms`）。
- `timeout`: 等待首条应用输出超时（不补零，无 `duration_ms`）。
- `unmeasured`: 因异常未能完成测量（不补零，无 `duration_ms`）。
- `failed`: 该阶段执行失败。
- `skipped`: 因前置阶段失败而跳过执行。

## 兼容演进规则

1. **向后兼容（`schema_version` 不变）**：
   - 允许新增**可选字段**；所有 Schema 均设置 `"additionalProperties": true`，旧消费者必须忽略未知字段。
   - 允许向日志/说明字符串中补充更清晰的诊断文案。
2. **破坏性变更（递增 `schema_version`）**：
   - 删除或重命名必填字段。
   - 修改现有字段类型或单位（例如将 `ms` 改为 `s`）。
   - 收紧既有枚举值或移除既有枚举成员。
   - 破坏性变更需新增 `schemas/cli/v<N>/` 目录与对应样例，不覆盖 `v1` 历史契约。

## 验证命令

```sh
cargo test -p ravomio-cli --test json_schema --locked
```

预期结果：所有 Schema 文件可解析为合法 JSON，全部 `schemas/cli/v1/examples/*.json` 样例（含成功、失败、可选字段缺失与新增未知字段样例）均通过对应版本校验。

## 主机模拟与板端测量说明

- `schemas/cli/v1/examples/` 中的数值为契约校验最小样例，不代表实测板端性能。
- 实际 `mio run --timings --json` 报告反映目标设备或主机环境的端到端耗时，引用性能数据时应分开标注**主机模拟**与**板端实测**。
