// 这里只验证真实 UI 到 IPC 的边界；规则接受/幂等/占用由 SQLite 测试验证。
import { test,expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import type { Page } from "@playwright/test";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async({page})=>{
  await installTauriShim(page);
  await page.addInitScript(()=>{
    localStorage.setItem("kaya",JSON.stringify({version:64,state:{locale:"zh-CN",messages:[],todoList:[],codingMode:false,
      activeModelId:"p_c0de0001:deepseek-v4-flash",modelLibrarySynced:true,
      llm:{provider:"openai-compatible",baseUrl:"https://api.deepseek.com/v1",model:"deepseek-v4-flash",thinking:false,maxContextMessages:50}}}));
    const yh=window.__YH_E2E__;
    const policy={revision:0,mode:"observe",rules:[],policy_version:"a".repeat(64),stall_after_ms:900000,watchdog_enabled:false,watchdog_cooldown_ms:900000};
    yh.setInvokeResult("coordination_proactivity_get",policy);
    yh.setInvokeResult("coordination_proactivity_projects",[{project_id:"prj_fixture",display_name:"/fixture/project"}]);
    yh.setInvokeResult("coordination_external_source_list",[]);
    yh.setInvokeResult("coordination_proactivity_observations_list",[]);
    yh.setInvokeResult("coordination_stall_state",[]);
    yh.setInvokeResult("coordination_cutover_status",{snapshot:{authority:"legacy",writer_epoch:0,tombstone:false},direction:null,legacy_gate_version:null,coordination_writes:false,reverse_ready:false,reverse_checkpoint:null});
  });
});

async function openAgents(page:Page){
  await page.goto("/");
  await waitForBoot(page, {timeout:15000});
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-coordination").click();
  return page.getByRole("region",{name:"受控主动性"});
}
async function assertNoExecution(page:Page){
  const calls=await page.evaluate(()=>window.__YH_E2E__.getInvokeLog());
  expect(calls.filter(c=>["llm_chat","agent_command","terminal_write","peer_task_dispatch","coordination_execution_effect_run","coordination_watchdog_request"].includes(c.cmd))).toEqual([]);
}

test("默认 observe 与 Watchdog 关闭，展开观察列表不启动 Chat",async({page})=>{
  const section=await openAgents(page);
  await expect(section.getByLabel("主动模式")).toHaveValue("observe");
  await expect(section.getByLabel("启用独立停滞分析")).toHaveCount(0);
  let calls=await page.evaluate(()=>window.__YH_E2E__.getInvokeLog());
  expect(calls.some(c=>c.cmd==="coordination_proactivity_observations_list")).toBe(false);
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem",{name:"协同规则",exact:true}).click();
  await page.getByRole("button",{name:"查看规则观察"}).click();
  await expect(page.getByText("暂无规则观察")).toBeVisible();
  calls=await page.evaluate(()=>window.__YH_E2E__.getInvokeLog());
  expect(calls.some(c=>c.cmd==="coordination_proactivity_observations_list")).toBe(true);
  await assertNoExecution(page);
});

test("auto 中没有执行授权的观察明确 blocked，UI 不尝试写入终端",async({page})=>{
  const section=await openAgents(page);
  const before=await page.evaluate(()=>window.__YH_E2E__.getShellWrites().length);
  await page.evaluate(()=>{
    window.__YH_E2E__.setInvokeResult("coordination_proactivity_set",{revision:1,mode:"auto",rules:[],policy_version:"b".repeat(64),stall_after_ms:900000,watchdog_enabled:false,watchdog_cooldown_ms:900000});
    window.__YH_E2E__.setInvokeResult("coordination_proactivity_observations_list",[{observation_id:"obs_fixture",trigger_id:"trigger_fixture",rule_id:"rule_fixture",rule_revision:1,policy_version:"b".repeat(64),decision:"blocked",reason_code:"execution_grant_required",proposed_goal_summary:"只读检查契约",created_at:"2026-11-03T00:00:00Z"}]);
  });
  await section.getByLabel("主动模式").selectOption("auto");
  await expect(section.getByLabel("主动模式")).toHaveValue("auto");
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem",{name:"协同规则",exact:true}).click();
  await page.getByRole("button",{name:"查看规则观察"}).click();
  await expect(page.getByRole("list",{name:"查看规则观察"})).toContainText("需要 Coding 模式和终端授权");
  await assertNoExecution(page);
  expect(await page.evaluate(()=>window.__YH_E2E__.getShellWrites().length)).toBe(before);
  const changed=await page.evaluate(()=>window.__YH_E2E__.getInvokeLog().find(c=>c.cmd==="coordination_proactivity_set"));
  expect(changed?.args).toEqual({args:{expected_revision:0,mode:"auto",stall_after_ms:900000,watchdog_enabled:false,watchdog_cooldown_ms:900000}});
});

test("旧设置 CAS 被拒后保持原模式并展示刷新动作",async({page})=>{
  const section=await openAgents(page);
  await page.evaluate(()=>window.__YH_E2E__.failCommand("coordination_proactivity_set","work_revision_conflict"));
  await section.getByLabel("主动模式").selectOption("auto");
  await expect(section.getByRole("alert")).toContainText("版本已变化");
  await expect(section.getByLabel("主动模式")).toHaveValue("observe");
  await expect(section.getByRole("button",{name:"刷新主动策略"})).toBeVisible();
  await assertNoExecution(page);
});
