// F8、F12–F17 永久回归：真实 chatApi / Channel，仅模拟 WebView 与合成后端。
import { afterEach, expect, it, vi } from 'vitest';
import type { CurrentSession, EngineEvent, HistoryMessage } from '../../../types/chat';

vi.mock('../../../lib/streamPerf', async (original) => ({
  ...await original<typeof import('../../../lib/streamPerf')>(), streamPerfEnabled: false,
}));
afterEach(() => vi.unstubAllGlobals());
const tick = () => new Promise<void>(resolve => setTimeout(resolve, 0));
const usage = { input_tokens: 1, output_tokens: 2, total_tokens: 3 };
const done = (message: string): Extract<EngineEvent,{type:'done'}> => ({type:'done', result:{message, thought:'', model:'test', tool_calls:[], usage}});
const delta = (text: string): EngineEvent => ({type:'message_delta',delta:text});
const user = (content: string): Extract<HistoryMessage,{role:'user'}> => ({role:'user',time:'t',content});
const reply = (content: string): HistoryMessage => ({role:'assistant',time:'t',content,token_usage:usage});
const session = (id: string, messages: HistoryMessage[]=[]): CurrentSession => ({id, messages, status:'active', compress_round:0});
function deferred<T>() {
  let resolve!: (value:T) => void;
  const promise = new Promise<T>(res => { resolve=res });
  return {promise, resolve};
}

type ChatArgs = {runId:string, onEvent:{id:number}, userInput:string, expectedSessionId:string};
async function setup() {
  vi.resetModules();
  const callbacks = new Map<number,(data:unknown) => void>();
  let next = 0;
  const listeners = new Map<string,number>();
  const backend = {
    disk: session('A',[user('A 的问题'),reply('A 的回复')]),
    read: vi.fn(async (): Promise<CurrentSession> => backend.disk),
    change: vi.fn(async (id:string): Promise<CurrentSession> => session(id)),
    chat: vi.fn(async (_args:ChatArgs): Promise<EngineEvent|null> => null),
    stop: vi.fn(),
    history: vi.fn(async () => ({chunk:null as number|null,has_earlier:false,messages:[] as HistoryMessage[]})),
  };
  vi.stubGlobal('window', { setTimeout, clearTimeout, __TAURI_INTERNALS__: {
    transformCallback(fn:(data:unknown)=>void) { callbacks.set(++next,fn); return next },
    unregisterCallback(id:number) {callbacks.delete(id)},
    async invoke(cmd:string,args:ChatArgs & {event:string,handler:number,id:string}) {
      switch(cmd) {
        case 'plugin:event|listen': listeners.set(args.event,args.handler); return args.handler;
        case 'init_session': return null;
        case 'get_current_session': return backend.read();
        case 'load_session_history': return backend.history();
        case 'get_context_usage': return {used_tokens:1,threshold:10,estimated:false};
        case 'list_sessions': return ['A','B'].map(id=>({id,title:id,created_at:1,status:id===backend.disk.id?'active':'archived'}));
        case 'switch_session': return backend.change(args.id);
        case 'chat': return backend.chat(args);
        case 'stop_chat': return backend.stop(args.runId);
        default: throw new Error(`未模拟的 IPC ${cmd}`);
      }
    },
  }});
  const api = await import('./useChatStore');
  const {runInit} = await import('./store/lifecycle');
  const store = api.getChatStore();
  api.initSessionEvents();
  await runInit(store);
  await api.refreshSessions(store);
  const fire = (event:string,payload:unknown) => callbacks.get(listeners.get(event)!)!({event,id:1,payload});
  const update = (run_id:string) => fire('session-updated',{run_id});
  const bg = (run_id:string,event:EngineEvent,source='qq') => fire('session-event',{run_id,origin:{source,trust:'owner',run_id},event});
  const channel = (args:ChatArgs,index:number,message:EngineEvent) => callbacks.get(args.onEvent.id)!({index,message});
  return {backend,store,api,update,bg,channel,runInit};
}

it('C1 旧后台更新在归档 A 时到达，切换成功后发送时应显示 B', async () => {
  const {backend,store,api,update,channel} = await setup();
  const change = deferred<CurrentSession>();
  backend.change.mockReturnValueOnce(change.promise);
  const switching = api.switchSession(store,'B');
  expect(store.state.switching).toBe(true);
  update('finished-before-switch');
  await tick(); // get_current_session 在归档等待时仍是 A
  backend.disk = session('B',[user('B 的问题')]);
  change.resolve(backend.disk);
  await switching;
  const before = store.state;
  let target = '';
  backend.chat.mockImplementationOnce(async args => {
    target=backend.disk.id;
    expect(args.expectedSessionId).toBe('B');
    channel(args,0,delta('收到')); channel(args,1,done('收到')); return null;
  });
  const sent = await api.send(store,'继续');
  expect({shown:before.activeId,timeline:before.historySessionId,active:before.sessions.find(s=>s.status==='active')?.id,
    uncertain:before.sessionUncertain,sent,target}).toEqual({shown:'B',timeline:'B',active:'B',uncertain:false,sent:true,target:'B'});
});

it('C2 后台 Done 后快速跳过压缩，更新广播应补齐问题并清空流式槽', async () => {
  const {backend,store,bg,update} = await setup();
  const read = deferred<CurrentSession>();
  backend.read.mockReturnValueOnce(read.promise);
  bg('qq1',{type:'round_start'}); bg('qq1',delta('答'));
  backend.disk=session('A',[...backend.disk.messages,{...user('问'),meta:{source:'qq'}},reply('答')]);
  bg('qq1',done('答'));
  await tick();
  bg('qq1',{type:'compress_start'});
  bg('qq1',{type:'compress_done',success:false,error:null,outcome:'skipped'});
  update('qq1');
  read.resolve(backend.disk);
  await tick();
  expect({questions:store.state.messages.filter(m=>m.role==='user').map(m=>m.content),
    streaming:store.state.streaming,source:store.state.activeSource}).toEqual({questions:['A 的问题','问'],streaming:null,source:null});
});

it('C2b 上一轮回填结束不能解除新后台轮次的发送保护', async () => {
  const {backend,store,bg,update,api} = await setup();
  const read = deferred<CurrentSession>();
  backend.read.mockReturnValueOnce(read.promise);
  update('qq1'); await tick();
  const {flushStreams}=await import('./store/streaming');
  bg('qq2',{type:'round_start'});
  read.resolve(backend.disk); await tick();
  const source=store.state.activeSource;
  bg('qq2',delta('QQ 增量'));
  const pending=deferred<null>();
  backend.chat.mockReturnValueOnce(pending.promise);
  const sending=api.send(store,'不应发送');
  flushStreams(); // 在桌面排队时触发真实合帧函数
  const stream=store.state.streaming;
  pending.resolve(null);
  const accepted=await sending;
  expect({source,accepted,calls:backend.chat.mock.calls.length,stream:stream?.source,text:stream?.content})
    .toEqual({source:'qq',accepted:false,calls:0,stream:'qq',text:'QQ 增量'});
});

it('C2c 飞书排队取消的 stopped 早于单写锁，不能截断仍执行的 QQ 轮次', async () => {
  const {store,bg}=await setup();
  const {flushStreams}=await import('./store/streaming');
  bg('qq1',{type:'round_start'}); bg('qq1',delta('前半段'));
  bg('feishu2',{type:'stopped'},'feishu');
  await tick(); // 飞书取消正在排队等待写历史，QQ 仍在运行，磁盘是前一轮
  const active=store.state.activeSource;
  bg('qq1',delta('后半段')); flushStreams();
  expect({active,text:store.state.streaming?.content}).toEqual({active:'qq',text:'前半段后半段'});
});

it.each([false,true])('C3 大包增量经过真实 Channel，命令先返回 = %s', async commandFirst => {
  const {backend,store,api,channel,update} = await setup();
  const text='m'.repeat(9000);
  backend.chat.mockImplementationOnce(async args=>{
    backend.disk=session('A',[...backend.disk.messages,user(args.userInput),reply(text)]);
    channel(args,0,{type:'round_start'});
    if (!commandFirst) channel(args,1,delta(text));
    channel(args,2,done(text)); // 缺 index 1 时 Channel 将 index 2 暂存
    update(args.runId);
    return null; // 普通回复无 delivery
  });
  await api.send(store,'长回答');
  const args=backend.chat.mock.calls[0][0];
  if(commandFirst) channel(args,1,delta(text));
  update(args.runId); await tick();
  const last=store.state.messages[store.state.messages.length-1];
  expect({role:last?.role,length:last?.role==='assistant'?last.content.length:-1,busy:store.state.isBusy}).toEqual({role:'assistant',length:text.length,busy:false});
});

it('C3b 压缩结束晚于命令返回，已开始的气泡也应收尾', async () => {
  const {backend,store,api,channel,update}=await setup();
  backend.chat.mockImplementationOnce(async args=>{
    channel(args,0,delta('答')); channel(args,1,done('答')); channel(args,2,{type:'compress_start'});
    update(args.runId); return null;
  });
  await api.send(store,'问');
  const args=backend.chat.mock.calls[0][0];
  channel(args,3,{type:'compress_done',success:true,error:null,outcome:'completed'});
  expect(store.state.messages[store.state.messages.length-1]).toMatchObject({role:'compress',status:'done'});
});

it('C4 工具返回后保存失败，无流式气泡时仍应提示失败', async () => {
  const {backend,store,api,channel,update}=await setup();
  backend.chat.mockImplementationOnce(async args=>{
    channel(args,0,{type:'round_start'});
    channel(args,1,{type:'tool_call',id:'c',tool_name:'read_file',arguments:{}});
    channel(args,2,{type:'tool_result',id:'c',tool_name:'read_file',success:true,result:'ok',status:'success',duration_ms:1,queue_ms:0});
    update(args.runId); throw new Error('保存失败');
  });
  expect(await api.send(store,'读取')).toBe(false);
  expect(store.state.messages.find(m=>m.role==='tool')).toMatchObject({tool:{status:'success'}});
  expect(store.state.messages[store.state.messages.length-1]).toMatchObject({role:'assistant',status:'error'});
});

it.each(['task','scheduler'])('C6 任务历史能读出来源 %s 的旧记录', async source => {
  const {api,backend}=await setup();
  // session/store/review6_c_tests.rs 中的兼容样本，经 MessageOrigin::serialize 原样写回。
  backend.disk=JSON.parse(JSON.stringify({...session('A'),messages:[{...user('任务输入'),meta:{source,task_id:'task-a'}},reply('任务回复')]}));
  expect((await api.loadTaskMessages('task-a')).map(m=>m.role)).toEqual(['user','assistant']);
});

it('C4b 排队取消先收到 stopped、后端补记失败，最终只应有一条带失败说明的终态', async () => {
  const {api,store,backend,channel,update}=await setup();
  const saved=deferred<null>();
  backend.chat.mockReturnValueOnce(saved.promise.then(()=>{throw new Error('补记失败')}));
  const offset=store.state.messages.length;
  const sending=api.send(store,'排队');
  const args=backend.chat.mock.calls[0][0];
  api.stop(store);
  channel(args,0,{type:'stopped'});
  expect(store.state.isBusy).toBe(true);
  update(args.runId); saved.resolve(null);
  expect(await sending).toBe(false);
  expect(store.state.messages.slice(offset).filter(m=>m.role==='assistant').map(m=>m.status)).toEqual(['error']);
});

it('对照 排队停止先收到 stopped，等保存后回读，只显示一次已停止', async () => {
  const {api,store,backend,channel,update}=await setup();
  const saved=deferred<null>();
  backend.chat.mockReturnValueOnce(saved.promise);
  const sending=api.send(store,'排队');
  const args=backend.chat.mock.calls[0][0];
  api.stop(store);
  expect(backend.stop).toHaveBeenCalledWith(args.runId);
  channel(args,0,{type:'stopped'});
  expect(store.state.isBusy).toBe(true);
  backend.disk=session('A',[...backend.disk.messages,user('排队'),{role:'assistant',time:'t',content:'',token_usage:usage,
    origin:{source:'desktop',run_id:args.runId,run_status:'stopped'}}]);
  update(args.runId); saved.resolve(null); await sending;
  expect(store.state.isBusy).toBe(false);
  expect(store.state.messages.filter(m=>m.role==='assistant' && m.status==='stopped')).toHaveLength(1);
});

it('切换失败并有后台更新时恢复 A，随后携 A 身份发送', async () => {
  const {backend,store,api,update,channel}=await setup();
  const change=deferred<CurrentSession>();
  backend.change.mockImplementationOnce(async()=>{await change.promise;throw new Error('synthetic switch failure')});
  const work=api.switchSession(store,'B');
  update('finished');
  expect(await api.send(store,'切换中保留')).toBe(false);
  change.resolve(backend.disk);
  await work;
  expect(store.state).toMatchObject({activeId:'A',historySessionId:'A',switching:false,sessionUncertain:false});
  backend.chat.mockImplementationOnce(async args=>{
    expect(args.expectedSessionId).toBe('A');
    channel(args,0,delta('已恢复'));channel(args,1,done('已恢复'));return null;
  });
  expect(await api.send(store,'恢复后正常')).toBe(true);
});

it('IPC 身份冲突保留输入所需失败返回，恢复后可正常发送', async () => {
  const {backend,store,api,channel}=await setup();
  backend.chat.mockImplementationOnce(async args=>{
    expect(args.expectedSessionId).toBe('A');
    backend.disk=session('B');
    throw new Error('当前会话已变化，请重新读取会话后发送；输入尚未执行');
  });
  expect(await api.send(store,'保留草稿')).toBe(false);
  expect(store.state.messages[store.state.messages.length-1]).toMatchObject({role:'assistant',status:'error'});
  expect(store.state.sessionUncertain).toBe(true);
  expect(await api.send(store,'冲突后禁发')).toBe(false);
  await api.retrySession(store);
  expect(store.state).toMatchObject({activeId:'B',historySessionId:'B',sessionUncertain:false});
  backend.chat.mockImplementationOnce(async args=>{
    expect(args.expectedSessionId).toBe('B');channel(args,0,delta('好'));channel(args,1,done('好'));return null;
  });
  expect(await api.send(store,'保留草稿')).toBe(true);
});

it('命令先返回后压缩开始结束仍归同一 run，新轮到来后旧增量及终态不重复', async () => {
  const {backend,store,api,channel}=await setup();
  backend.chat.mockImplementationOnce(async args=>{
    channel(args,0,delta('唯一正文'));channel(args,1,done('唯一正文'));return null;
  });
  await api.send(store,'第一轮');
  const old=backend.chat.mock.calls[0][0];
  channel(old,2,{type:'compress_start'});
  channel(old,3,{type:'compress_start'});
  channel(old,4,{type:'compress_done',success:true,outcome:'completed'});
  channel(old,5,done('唯一正文'));
  channel(old,6,{type:'error',code:1,message:'INTERNAL_LATE'});
  expect(store.state.messages.filter(m=>m.role==='assistant' && m.content==='唯一正文')).toHaveLength(1);
  expect(store.state.messages.filter(m=>m.role==='compress')).toMatchObject([{status:'done'}]);
  backend.disk=session('B');backend.change.mockResolvedValueOnce(backend.disk);
  await api.switchSession(store,'B');
  channel(old,7,delta('旧增量'));channel(old,8,{type:'compress_start'});
  expect(store.state.messages).toEqual([]);
});

it('后台压缩按 run 收尾，切换后的旧压缩和增量不写入新会话', async () => {
  const {backend,store,api,bg}=await setup();
  bg('old',{type:'round_start'});bg('old',delta('答'));
  bg('old',done('答'));await tick();
  bg('old',{type:'compress_start'});
  bg('new',{type:'compress_start'});
  bg('old',{type:'compress_done',success:true,outcome:'completed'});
  expect(store.state.messages.filter(m=>m.role==='compress')).toMatchObject([{runId:'old',status:'done'},{runId:'new',status:'running'}]);
  backend.disk=session('B');backend.change.mockResolvedValueOnce(backend.disk);
  await api.switchSession(store,'B');
  bg('old',{type:'compress_start'});bg('new',{type:'compress_done',success:true});bg('old',delta('旧正文'));
  expect(store.state.messages).toEqual([]);
});

it('工具前正文、所有工具 ID 和空末轮不会被累计 Done 重播', async () => {
  const {backend,store,api,channel}=await setup();
  backend.chat.mockImplementationOnce(async args=>{
    channel(args,0,delta('工具前正文'));
    channel(args,1,{type:'tool_call',id:'a',tool_name:'read_file'});
    channel(args,2,{type:'tool_call',id:'b',tool_name:'read_file'});
    channel(args,3,{type:'tool_result',id:'b',tool_name:'read_file',success:true,result:'B'});
    channel(args,4,{type:'tool_result',id:'a',tool_name:'read_file',success:true,result:'A'});
    channel(args,5,{type:'round_start'});channel(args,6,done('工具前正文'));
    return null;
  });
  expect(await api.send(store,'工具')).toBe(true);
  expect(store.state.messages.filter(m=>m.role==='assistant').map(m=>m.content)).toEqual(['A 的回复','工具前正文']);
  expect(store.state.messages.filter(m=>m.role==='tool').map(m=>[m.tool.id,m.tool.result])).toEqual([['a','A'],['b','B']]);
});

it('附件回包先于工具 Channel 时回读保留所有工具及附件各一次', async () => {
  const {backend,store,api,channel}=await setup();
  const delivery={message_id:'synthetic-delivery',content:'末轮',thought:'',attachments:[{id:'file',name:'synthetic.txt',mime:'text/plain',size:1,kind:'file' as const}]};
  backend.chat.mockImplementationOnce(async args=>{
    backend.disk=session('A',[...backend.disk.messages,user('交付'),reply('工具前'),
      {role:'tool',time:'t',tool_call_id:'attach',name:'attach_file',success:true,content:'ok'},
      {...reply('末轮'),role:'assistant',origin:{source:'desktop',desktop_delivery:delivery},token_usage:usage},
    ]);
    channel(args,1,{type:'tool_call',id:'attach',tool_name:'attach_file'});
    channel(args,2,{...done('工具前末轮'),type:'done',delivery});
    return {...done('工具前末轮'),type:'done',delivery};
  });
  await api.send(store,'交付');const args=backend.chat.mock.calls[0][0];
  channel(args,0,delta('工具前'));
  expect(store.state.messages.filter(m=>m.role==='tool')).toMatchObject([{tool:{id:'attach',status:'success'}}]);
  expect(store.state.messages.filter(m=>m.id===delivery.message_id)).toHaveLength(1);
  expect(store.state.messages.filter(m=>m.role==='assistant').map(m=>m.content)).toEqual(['A 的回复','工具前','末轮']);
});

it('已保存但权威回读失败时返回成功并暂停发送，避免重试已执行操作', async () => {
  const {backend,store,api}=await setup();
  backend.read.mockRejectedValueOnce(new Error('synthetic read failure'));
  expect(await api.send(store,'已执行')).toBe(true);
  expect(store.state).toMatchObject({sessionUncertain:true,isBusy:false});
  expect(store.state.sessionError).toContain('本轮已执行');
  expect(await api.send(store,'不能继续')).toBe(false);
});

it('来源筛选可连续跨空页，读取失败保留游标并可重试', async () => {
  const {backend,store,api,runInit}=await setup();
  const {filterBySource}=await import('./store/reducer');
  backend.disk={...backend.disk,compress_round:4};
  backend.history.mockResolvedValueOnce({chunk:4,has_earlier:true,messages:[]});
  await runInit(store);
  expect(filterBySource(store.state.messages,'task')).toEqual([]);
  backend.history.mockResolvedValueOnce({chunk:3,has_earlier:true,messages:[user('空页')]});
  await api.loadEarlier(store);
  expect(filterBySource(store.state.messages,'task')).toEqual([]);
  backend.history.mockRejectedValueOnce(new Error('synthetic read failure'));
  await api.loadEarlier(store);
  expect(store.state).toMatchObject({earliestChunk:3,hasEarlier:true,loadingEarlier:false});
  backend.history.mockResolvedValueOnce({chunk:1,has_earlier:false,messages:[{...user('旧任务'),meta:JSON.parse('{"source":"scheduler","task_id":"old"}')} ,reply('旧任务回复')]});
  await api.loadEarlier(store);
  expect(filterBySource(store.state.messages,'task').map(m=>m.role)).toEqual(['user','assistant']);
  expect(store.state.hasEarlier).toBe(false);
});

it.each([
  ['当前处于配置恢复模式，请保存有效配置并重启应用', '重启应用'],
  ['配置待恢复，请保全原件，修复后在设置中重新读取', '重新读取主配置'],
])('配置拒绝时保留草稿且不留下未执行的消息 %s', async (error, hint) => {
  const { backend, store, api } = await setup();
  const before = store.state.messages;
  backend.chat.mockRejectedValueOnce(error);
  expect(await api.send(store, '尚未执行')).toBe(false);
  expect(store.state.sessionError).toContain(hint);
  expect(store.state.messages).toEqual(before);
  expect(store.state.streaming).toBeNull();
  expect(store.state.isBusy).toBe(false);
});

it('历史结构错误提示手动检查，并保留当前消息和发送能力', async () => {
  const { backend, store, runInit } = await setup();
  backend.disk.compress_round = 1;
  backend.history.mockRejectedValueOnce('会话结构异常，PRIVATE_DETAIL');
  await runInit(store);
  expect(store.state.sessionError).toContain('设置 → 数据维护');
  expect(store.state.sessionError).not.toContain('PRIVATE_DETAIL');
  expect(store.state.messages.length).toBe(2);
  expect(store.state.sessionUncertain).toBe(false);
});

it('只有实际的结构错误引导维护，普通失败提供重试恢复入口', async () => {
  const { backend, store, api } = await setup();
  backend.chat.mockRejectedValueOnce('网络故障 PRIVATE_DETAIL');
  await api.send(store, '普通失败');
  expect(store.state.sessionError).toContain('重试恢复');
  expect(store.state.sessionError).not.toMatch(/数据维护|PRIVATE_DETAIL/);
  await api.retrySession(store);
  backend.chat.mockRejectedValueOnce('会话结构异常，请在设置 → 数据维护中检查会话结构。');
  await api.send(store, '结构错误');
  expect(store.state.sessionError).toContain('设置 → 数据维护');
  expect(store.state.sessionUncertain).toBe(true);
});
