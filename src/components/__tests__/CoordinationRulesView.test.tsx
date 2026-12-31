import { act,render,screen,fireEvent,waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach,beforeEach,describe,it,expect } from "vitest";
import { CoordinationRulesView } from "../CoordinationRulesView";
import { invokeMock } from "../../test/setup";
import { useStore } from "../../lib/store";
import type { ProactivityPolicy } from "../../lib/coordinationProactivityTypes";
import { SettingsNavigationHarness } from "../../test/SettingsNavigationHarness";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";
let policy:ProactivityPolicy;
afterEach(()=>resolveDraftLeave("continue"));
beforeEach(()=>{
  policy={revision:0,mode:"observe",rules:[],policy_version:"v1",stall_after_ms:900000,watchdog_enabled:false,watchdog_cooldown_ms:900000};
  useStore.setState({messages:[]});
  invokeMock.mockImplementation(async(cmd,args)=>{
    if(cmd==="coordination_proactivity_get")return structuredClone(policy);
    if(cmd==="coordination_external_source_list"||cmd==="coordination_stall_state"||cmd==="coordination_proactivity_observations_list")return [];
    if(cmd==="coordination_proactivity_set"){
      const input=(args as {args:{expected_revision:number;mode:ProactivityPolicy["mode"];watchdog_enabled:boolean}}).args;
      if(input.expected_revision!==policy.revision)throw new Error("work_revision_conflict");
      policy={...policy,...input,revision:policy.revision+1};return structuredClone(policy);
    }
  });
});
describe("coordination rule management",()=>{
  it.each(["rule","source","event"] as const)("%s 输入离开仅能放弃，不以通用保存创建规则、接入外部源或导入事件",async(kind)=>{
    render(<SettingsNavigationHarness><CoordinationRulesView /></SettingsNavigationHarness>);
    await screen.findByRole("button",{name:"新增规则"});
    if(kind==="rule"){
      fireEvent.click(screen.getByRole("button",{name:"新增规则"}));
      fireEvent.change(screen.getByLabelText("固定工作目标"),{target:{value:"草稿"}});
    }else{
      fireEvent.click(screen.getByText("外部 PR / CI 来源"));
      fireEvent.change(screen.getByLabelText(kind==="source"?"连接标识（仓库名等，不填凭据）":"有限状态摘要"),{target:{value:"草稿"}});
    }
    fireEvent.click(screen.getByText("Leave editor"));
    await waitFor(()=>expect(getDraftLeave()?.canSave).toBe(false));
    await act(async()=>resolveDraftLeave("continue"));
    expect(screen.queryByText("Destination reached")).toBeNull();
    fireEvent.click(screen.getByText("Leave editor"));
    await waitFor(()=>expect(getDraftLeave()).not.toBeNull());
    await act(async()=>resolveDraftLeave("discard"));
    expect(await screen.findByText("Destination reached")).toBeInTheDocument();
    expect(invokeMock.mock.calls.filter(([cmd])=>/rule_upsert|source_upsert|event_import|cutover_begin/.test(cmd))).toEqual([]);
  });
  it.each(["success","conflict"] as const)("已有规则跨页保存 %s 保留编辑起始版本",async(outcome)=>{
    policy.rules=[{rule_id:"rule-1",revision:2,enabled:true,summary:"固定只读检查",rule_hash:"a".repeat(64),trigger_classes:["project_evidence"],source_ids:[],project_scope:["project-1"],action_scope:["read"],resource_scope:[],speculation:"read_only",max_active_work:1,cooldown_ms:900000,acceptance_criteria:[{kind:"manual_confirmation",summary:"检查通过",hash:"b".repeat(64)}],created_by:"local_user",created_at:"2026-11-03T00:00:00Z"}];
    const base=invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async(cmd,args)=>{
      if(cmd==="coordination_proactive_rule_upsert"){
        if(outcome==="conflict")throw new Error("work_revision_conflict");
        return {...policy,revision:1};
      }
      return base(cmd,args);
    });
    render(<SettingsNavigationHarness><CoordinationRulesView /></SettingsNavigationHarness>);
    fireEvent.click(await screen.findByRole("button",{name:"编辑"}));
    fireEvent.change(screen.getByLabelText("固定工作目标"),{target:{value:"新草稿"}});
    fireEvent.click(screen.getByText("Leave editor"));
    await waitFor(()=>expect(getDraftLeave()?.canSave).toBe(true));
    await act(async()=>resolveDraftLeave("save"));
    if(outcome==="conflict"){
      await screen.findByRole("alert");
      expect(screen.getByLabelText("固定工作目标")).toHaveValue("新草稿");
      expect(screen.queryByText("Destination reached")).toBeNull();
    }else expect(await screen.findByText("Destination reached")).toBeInTheDocument();
    expect(invokeMock).toHaveBeenCalledWith("coordination_proactive_rule_upsert",{args:expect.objectContaining({
      expected_policy_revision:0,expected_rule_revision:2,rule:expect.objectContaining({summary:"新草稿"}),
    })});
  });
  it.each([
    ["other","规则 B","B 检查通过",5],
    ["new","","",null],
    ["same","规则 A 已保存","A 新验收标准",3],
  ] as const)("保存后切换到 %s 规则，使用保存后的内容和版本继续编辑",async(target,goal,criterion,ruleRevision)=>{
    const ruleA:ProactivityPolicy["rules"][number]={rule_id:"rule-a",revision:2,enabled:true,summary:"规则 A",rule_hash:"a".repeat(64),trigger_classes:["project_evidence"],source_ids:[],project_scope:["project-1"],action_scope:["read"],resource_scope:[],speculation:"read_only",max_active_work:1,cooldown_ms:900000,acceptance_criteria:[{kind:"manual_confirmation",summary:"A 检查通过",hash:"b".repeat(64)}],created_by:"local_user",created_at:"2026-11-03T00:00:00Z"};
    policy.rules=[ruleA,{...structuredClone(ruleA),rule_id:"rule-b",revision:5,summary:"规则 B",acceptance_criteria:[{kind:"manual_confirmation",summary:"B 检查通过",hash:"c".repeat(64)}]}];
    const base=invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async(cmd,args)=>{
      if(cmd==="coordination_proactivity_projects")return[{project_id:"project-1",display_name:"项目一"}];
      if(cmd==="coordination_proactive_rule_upsert"){
        const input=(args as {args:{expected_policy_revision:number;expected_rule_revision:number|null;rule:typeof ruleA}}).args;
        const current=policy.rules.find(rule=>rule.rule_id===input.rule.rule_id);
        if(input.expected_policy_revision!==policy.revision||input.expected_rule_revision!==(current?.revision??null))throw new Error("work_revision_conflict");
        const saved={...structuredClone(input.rule),revision:(current?.revision??0)+1};
        policy={...policy,revision:policy.revision+1,rules:current?policy.rules.map(rule=>rule.rule_id===saved.rule_id?saved:rule):[...policy.rules,saved]};
        return structuredClone(policy);
      }
      return base(cmd,args);
    });
    render(<SettingsNavigationHarness><CoordinationRulesView /></SettingsNavigationHarness>);
    fireEvent.click((await screen.findAllByRole("button",{name:"编辑"}))[0]);
    fireEvent.change(screen.getByLabelText("固定工作目标"),{target:{value:"规则 A 已保存"}});
    fireEvent.change(screen.getByLabelText("验收标准"),{target:{value:"A 新验收标准"}});
    fireEvent.click(target==="new"?screen.getByRole("button",{name:"新增规则"}):screen.getAllByRole("button",{name:"编辑"})[target==="other"?1:0]);
    await waitFor(()=>expect(getDraftLeave()?.canSave).toBe(true));
    await act(async()=>resolveDraftLeave("save"));
    await waitFor(()=>expect(screen.getByRole("button",{name:"保存规则"})).toBeEnabled());
    expect(screen.getByLabelText("固定工作目标")).toHaveValue(goal);
    expect(screen.getByLabelText("验收标准")).toHaveValue(criterion);
    fireEvent.change(screen.getByLabelText("固定工作目标"),{target:{value:"连续编辑完成"}});
    fireEvent.change(screen.getByLabelText("验收标准"),{target:{value:"最终验收标准"}});
    fireEvent.click(screen.getByRole("button",{name:"保存规则"}));
    await waitFor(()=>expect(screen.queryByRole("button",{name:"保存规则"})).toBeNull());
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByText(/连续编辑完成 ·/)).toBeInTheDocument();
    const saves=invokeMock.mock.calls.filter(([cmd])=>cmd==="coordination_proactive_rule_upsert");
    expect(saves).toHaveLength(2);
    expect(saves[1][1]).toEqual({args:expect.objectContaining({
      expected_policy_revision:1,expected_rule_revision:ruleRevision,
      rule:expect.objectContaining({summary:"连续编辑完成",acceptance_criteria:[expect.objectContaining({summary:"最终验收标准"})]}),
    })});
  });
  it("观察列表只在用户展开后读取，不追加Chat",async()=>{
    render(<CoordinationRulesView />);await screen.findByRole("button",{name:"新增规则"});
    expect(invokeMock.mock.calls.map(c=>c[0])).not.toContain("coordination_proactivity_observations_list");
    fireEvent.click(screen.getByRole("button",{name:"查看规则观察"}));
    await waitFor(()=>expect(invokeMock.mock.calls.map(c=>c[0])).toContain("coordination_proactivity_observations_list"));
    expect(useStore.getState().messages).toEqual([]);
  });
  it("新规则使用已有Agent进展来源，并将书面目标和范围提交到后端",async()=>{
    const base=invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async(cmd,args)=>{
      if(cmd==="coordination_proactivity_projects")return[{project_id:"project-1",display_name:"项目一"}];
      if(cmd==="coordination_proactive_rule_upsert")return{...policy,revision:1};
      return base(cmd,args);
    });
    render(<CoordinationRulesView />);
    fireEvent.click(await screen.findByRole("button",{name:"新增规则"}));
    expect(screen.getByLabelText("触发类型")).toHaveValue("agent_progress");
    expect(screen.queryByRole("option",{name:/定时事件/})).toBeNull();
    expect(screen.queryByRole("option",{name:/任务就绪/})).toBeNull();
    fireEvent.change(screen.getByLabelText("固定工作目标"),{target:{value:"只读核对本次变更的测试证据"}});
    fireEvent.change(screen.getByLabelText("验收标准"),{target:{value:"列出通过与缺失的测试证据"}});
    fireEvent.change(screen.getByLabelText("允许的资源或相对路径（逗号分隔）"),{target:{value:"src, tests"}});
    fireEvent.click(screen.getByRole("button",{name:"保存规则"}));
    await waitFor(()=>expect(screen.queryByRole("button",{name:"保存规则"})).toBeNull());
    const submitted=invokeMock.mock.calls.find(c=>c[0]==="coordination_proactive_rule_upsert")?.[1] as {args:{rule:unknown}}|undefined;
    expect(submitted?.args.rule).toMatchObject({summary:"只读核对本次变更的测试证据",trigger_classes:["agent_progress"],project_scope:["project-1"],resource_scope:["src","tests"],acceptance_criteria:[{summary:"列出通过与缺失的测试证据"}]});
  });
  it.each([
    ["允许的来源","source_ids","ext:ci, ext:pr, ",["ext:ci","ext:pr"]],
    ["允许的资源或相对路径（逗号分隔）","resource_scope","src, tst, ",["src","tst"]],
  ] as const)("逐字编辑%s保留分隔符，保存时才解析列表",async(label,field,text,expected)=>{
    const user=userEvent.setup({pointerEventsCheck:0});
    const base=invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async(cmd,args)=>{
      if(cmd==="coordination_proactivity_projects")return[{project_id:"project-1",display_name:"项目一"}];
      if(cmd==="coordination_proactive_rule_upsert")return{...policy,revision:1};
      return base(cmd,args);
    });
    render(<CoordinationRulesView />);
    fireEvent.click(await screen.findByRole("button",{name:"新增规则"}));
    fireEvent.change(screen.getByLabelText("固定工作目标"),{target:{value:"检查测试"}});
    fireEvent.change(screen.getByLabelText("验收标准"),{target:{value:"测试通过"}});
    const input=screen.getByLabelText(label);
    await user.type(input,text);
    expect(input).toHaveValue(text);
    fireEvent.click(screen.getByRole("button",{name:"保存规则"}));
    await waitFor(()=>expect(screen.queryByRole("button",{name:"保存规则"})).toBeNull());
    expect(invokeMock).toHaveBeenCalledWith("coordination_proactive_rule_upsert",{
      args:expect.objectContaining({rule:expect.objectContaining({[field]:expected})}),
    });
  });
  it.each([
    "success","failure",
  ] as const)("规则保存挂起时冻结草稿，%s后正确收尾",async(outcome)=>{
    const user=userEvent.setup({pointerEventsCheck:0});
    const base=invokeMock.getMockImplementation()!;
    let finish!:(value:ProactivityPolicy)=>void;
    let fail!:(reason:Error)=>void;
    let submitted!:ProactivityPolicy["rules"][number];
    invokeMock.mockImplementation(async(cmd,args)=>{
      if(cmd==="coordination_proactivity_projects")return[{project_id:"project-1",display_name:"项目一"}];
      if(cmd==="coordination_proactive_rule_upsert"){
        submitted=(args as {args:{rule:typeof submitted}}).args.rule;
        return new Promise<ProactivityPolicy>((resolve,reject)=>{finish=resolve;fail=reject;});
      }
      return base(cmd,args);
    });
    render(<CoordinationRulesView />);
    fireEvent.click(await screen.findByRole("button",{name:"新增规则"}));
    const drafts=[
      [screen.getByLabelText("固定工作目标"),"检查测试"],
      [screen.getByLabelText("允许的来源"),"external:ci"],
      [screen.getByLabelText("允许的资源或相对路径（逗号分隔）"),"src"],
      [screen.getByLabelText("验收标准"),"测试通过"],
    ] as const;
    for(const [input,value] of drafts)fireEvent.change(input,{target:{value}});
    const editor=drafts[0][0].closest(".agents-runtime-form")!;
    fireEvent.click(screen.getByRole("button",{name:"保存规则"}));
    await waitFor(()=>expect(finish).toBeTypeOf("function"));
    for(const [input,value] of drafts){
      await user.type(input,"x");
      expect(input).toHaveValue(value);
    }
    for(const input of editor.querySelectorAll("input,select"))expect(input).toBeDisabled();
    expect(submitted).toMatchObject({summary:"检查测试",source_ids:["external:ci"],resource_scope:["src"],acceptance_criteria:[{summary:"测试通过"}]});
    await act(async()=>{
      if(outcome==="success")finish({...policy,revision:1,rules:[submitted]});
      else fail(new Error("work_revision_conflict"));
    });
    if(outcome==="success"){
      expect(screen.queryByRole("button",{name:"保存规则"})).toBeNull();
      fireEvent.click(screen.getByRole("button",{name:"编辑"}));
      expect(screen.getByLabelText("固定工作目标")).toHaveValue("检查测试");
      expect(screen.getByLabelText("允许的来源")).toHaveValue("external:ci");
    }else{
      expect(screen.getByRole("alert")).toBeInTheDocument();
      for(const input of editor.querySelectorAll("input,select"))expect(input).toBeEnabled();
      await user.type(drafts[0][0],"x");
      expect(drafts[0][0]).toHaveValue("检查测试x");
    }
  });
  it.each([
    ["scheduled","定时事件（尚不可用）"],
    ["task_ready","任务就绪（尚不可用）"],
  ] as const)("历史%s规则明确不可用，编辑时不能将它作为可执行来源选择",async(trigger,label)=>{
    policy.rules=[{rule_id:"rule-1",revision:2,enabled:true,summary:"固定只读检查",rule_hash:"a".repeat(64),trigger_classes:[trigger],source_ids:[],project_scope:["project-1"],action_scope:["read"],resource_scope:[],speculation:"read_only",max_active_work:1,cooldown_ms:900000,acceptance_criteria:[{kind:"manual_confirmation",summary:"检查通过",hash:"b".repeat(64)}],created_by:"local_user",created_at:"2026-11-03T00:00:00Z"}];
    render(<CoordinationRulesView />);
    fireEvent.click(await screen.findByRole("button",{name:"编辑"}));
    expect(screen.getByLabelText("触发类型")).toHaveValue(trigger);
    expect(screen.getByRole("option",{name:label})).toBeDisabled();
  });
  it("规则编辑保留打开时的策略版本，迟到保存不会覆盖新策略",async()=>{
    policy.rules=[{rule_id:"rule-1",revision:2,enabled:true,summary:"固定只读检查",rule_hash:"a".repeat(64),trigger_classes:["project_evidence"],source_ids:[],project_scope:["project-1"],action_scope:["read"],resource_scope:[],speculation:"read_only",max_active_work:1,cooldown_ms:900000,acceptance_criteria:[{kind:"manual_confirmation",summary:"检查通过",hash:"b".repeat(64)}],created_by:"local_user",created_at:"2026-11-03T00:00:00Z"}];
    const base=invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async(cmd,args)=>{
      if(cmd==="coordination_proactive_rule_upsert"){
        const input=(args as {args:{expected_policy_revision:number;expected_rule_revision:number}}).args;
        expect(input.expected_policy_revision).toBe(0);expect(input.expected_rule_revision).toBe(2);
        throw new Error("work_revision_conflict");
      }return base(cmd,args);
    });
    render(<CoordinationRulesView />);fireEvent.click(await screen.findByRole("button",{name:"编辑"}));
    policy={...policy,revision:1,mode:"off"};
    fireEvent.click(screen.getByRole("button",{name:"刷新主动策略"}));
    await waitFor(()=>expect(screen.getByRole("button",{name:"刷新主动策略"})).toBeEnabled());
    fireEvent.click(screen.getByRole("button",{name:"保存规则"}));await screen.findByRole("alert");
    expect(screen.getByRole("button",{name:"保存规则"})).toBeInTheDocument();
  });
  it("旧策略启用时仍只显示确定性停滞，不提供独立分析",async()=>{
    policy.watchdog_enabled=true;
    const base=invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async(cmd,args)=>{
      if(cmd==="coordination_stall_state")return[{assignment_id:"assignment-1",assignment_revision:7,instance:{device_id:"device-a",pane_id:"pane-1",agent_id:"kimi-code",generation:"42:1",native_session_id:null},last_progress_revision:0,last_progress_at:"2026-11-03T00:00:00Z",stall_epoch:1,state:"stalled",watchdog_requested_at:null,revision:2}];
      return base(cmd,args);
    });
    render(<CoordinationRulesView />);fireEvent.click(await screen.findByRole("button",{name:"查看停滞状态"}));
    expect(await screen.findByText(/kimi-code/)).toBeInTheDocument();
    expect(screen.queryByRole("button",{name:"分析停滞"})).toBeNull();
    expect(invokeMock.mock.calls.map(c=>c[0])).not.toContain("coordination_watchdog_request");
  });
});
