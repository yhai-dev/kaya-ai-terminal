import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";

test("协调工作投影与精确计划批准保持安静，未知占用不被旧队列接管", async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    localStorage.setItem("kaya", JSON.stringify({ version: 64, state: {
      locale: "zh-CN", todoDockOpen: true, codingMode: false,
      activeModelId: "p_c0de0001:deepseek-v4-flash", modelLibrarySynced: true,
      llm: { provider: "openai-compatible", baseUrl: "https://api.deepseek.com/v1", model: "deepseek-v4-flash", maxContextMessages: 50, thinking: false },
      messages: [], todoList: [],
    } }));
    const authority = { authority: "coordination", writer_epoch: 1, tombstone: false };
    const node = { work_item_id: "wi_api", project_id: "project_api", goal_summary: "更新 API 契约", acceptance_criteria: [{ kind: "test", summary: "契约测试通过", hash: "a".repeat(64) }], target: null, required_capabilities: [], declared_write_scope: ["src"], required_resources: [], action_scope: ["read", "edit", "dispatch"], target_reason: "项目能力匹配" };
    const plan = { plan_id: "plan_api", revision: 2, source_trigger_id: "trigger_goal", plan_hash: "b".repeat(64), base_work_graph_revision: 4, policy_version: "c".repeat(64), status: "draft", nodes: [node], dependencies: [], approved_by: null, approved_at: null, created_at: "2026-11-03T00:00:00Z" };
    const yh = window.__YH_E2E__;
    yh.setInvokeResult("coordination_scheduling_authority", authority);
    yh.setInvokeResult("coordination_work_items_list", { authority, work_revision: 4, items: [{
      work_item_id: "wi_old", owner_device_id: "device_local", coordinator_epoch: 1, project_id: "project_api", mode: "observed", goal_summary: "旧执行等待对账", lifecycle: "open", outcome: null, waiting_on: "evidence", attention: "review", current_acceptance_id: null, revision: 1, created_at: "2026-11-03T00:00:00Z", updated_at: "2026-11-03T00:00:00Z", assignment: null,
      claim: { claim_id: "claim_old", execution_device_id: "device_local", execution_epoch: 1, execution_state: "unknown", occupancy: "held", confirmed: true, release_reason: null, revision: 1 },
    }] });
    yh.setInvokeResult("coordination_plan_list", [plan]);
    yh.setInvokeResult("coordination_plan_get", plan);
    yh.setInvokeResult("coordination_plan_approve", { plan: { ...plan, status: "approved" }, work_item_ids: ["wi_api"], work_revision: 5, duplicate: false });
  });
  await page.goto("/");
  const dock = page.getByTestId("coordination-work-dock");
  await expect(dock).toBeVisible();
  await expect(dock.getByText("占用中 · 状态不明")).toBeVisible();
  await expect(page.getByTestId("work-attention-dock")).toContainText("旧执行等待对账");
  await dock.getByRole("button", { name: "查看计划" }).click();
  await expect(page.getByTestId("coordination-plan-plan_api-2")).toBeVisible();
  await page.getByRole("button", { name: "批准此版本" }).click();
  await expect(page.getByText("计划已批准")).toBeVisible();
  const calls = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  const approval = calls.find((call) => call.cmd === "coordination_plan_approve");
  expect(approval?.args).toEqual({ args: { plan_id: "plan_api", revision: 2, plan_hash: "b".repeat(64), expected_work_graph_revision: 4, expected_writer_epoch: 1, policy_version: "c".repeat(64) } });
  expect(calls.filter((call) => ["llm_chat", "terminal_write", "peer_task_dispatch"].includes(call.cmd))).toEqual([]);
});

test("已批准但缺控制授权的工作明确待人工，按钮只请求授权卡", async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    localStorage.setItem("kaya",JSON.stringify({version:64,state:{locale:"zh-CN",todoDockOpen:true,codingMode:false,messages:[],todoList:[]}}));
    const authority={authority:"coordination",writer_epoch:1,tombstone:false};
    const target={device_id:"device_local",pane_id:"pane-a",agent_id:"claude-code",generation:"42:1",native_session_id:null};
    window.__YH_E2E__.setInvokeResult("coordination_scheduling_authority",authority);
    window.__YH_E2E__.setInvokeResult("coordination_work_items_list",{authority,work_revision:2,items:[{
      work_item_id:"wi_grant",owner_device_id:"device_local",coordinator_epoch:1,project_id:"project_api",mode:"managed",goal_summary:"等待授权的 API 工作",lifecycle:"open",outcome:null,waiting_on:"person",attention:"review",current_acceptance_id:null,revision:2,created_at:"2026-11-03T00:00:00Z",updated_at:"2026-11-03T00:00:00Z",assignment:null,claim:null,
      mandate:{revision:1,status:"active",project_scope:["project_api"],action_scope:["read","edit","dispatch"]},scheduler_block:{reason_code:"authorization_required",target},
    }]});
    window.__YH_E2E__.setInvokeResult("control_grant_request","emitted");
  });
  await page.goto("/");
  await expect(page.getByTestId("work-attention-dock")).toContainText("等待授权的 API 工作");
  await page.getByTestId("work-row-wi_grant").getByRole("button",{name:"等待授权的 API 工作"}).click();
  const actions = page.getByTestId("coordination-work-actions");
  await expect(actions.getByText("等待控制授权：请开启 Coding 模式并批准目标实例的终端控制。", { exact: true })).toBeVisible();
  await actions.getByRole("button",{name:"请求终端控制授权",exact:true}).click();
  await expect(page.getByText("授权卡已打开，请在待决区批准。")).toBeVisible();
  const calls=await page.evaluate(()=>window.__YH_E2E__.getInvokeLog());
  expect(calls.find((call)=>call.cmd==="control_grant_request")?.args).toEqual({tab_id:"pane-a"});
  expect(calls.filter((call)=>["llm_chat","terminal_write","agent_command","peer_task_dispatch"].includes(call.cmd))).toEqual([]);
});
