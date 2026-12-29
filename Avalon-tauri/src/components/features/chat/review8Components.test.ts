// F15、F17 永久组件回归：真实 Markdown SSR 与空页翻页入口。
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { expect, it, vi } from 'vitest';
import { MessageBubble } from './MessageBubble';
import { MessageList } from './MessageList';
import { createStore, applyEvent } from './useChatStore';
vi.mock('../../../hooks/useCodeTheme', () => ({useCodeTheme: () => ({codeTheme:'light',cycle:vi.fn()})}));
const usage = {input_tokens:1,output_tokens:2,total_tokens:3};
const delta = (text:string) => ({type:'message_delta' as const,delta:text});
it('C5 正文中断后，实时和历史气泡应同时显示已有内容及公开错误', async () => {
  const store=createStore();
  const api={applyEvent};
  const {mapHistoryMessages}=await import('./store/reducer');
  const text='PARTIAL_BODY';
  const error='模型回复未正常结束，以上是部分回复。';
  api.applyEvent(store,{type:'round_start'},'desktop','r');
  api.applyEvent(store,delta(text),'desktop','r');
  api.applyEvent(store,{type:'error',code:1,message:error},'desktop','r');
  const [history]=mapHistoryMessages([{role:'assistant',content:text,time:'t',token_usage:usage,
    origin:{source:'desktop',run_status:'failed',run_error:error+' INTERNAL_SUFFIX'}}],'A','cur');
  const control=renderToStaticMarkup(createElement(MessageBubble,{message:{role:'assistant',id:'ok',thought:'',content:text,status:'done'}}));
  expect(control).toContain(text);
  const html = [store.state.messages[store.state.messages.length-1]!,history].map(message=>renderToStaticMarkup(createElement(MessageBubble,{message})));
  for (const rendered of html) { expect(rendered).toContain(error); expect(rendered).not.toContain('INTERNAL_SUFFIX') }
  expect(html.map(s=>s.includes(text))).toEqual([true,true]);
});

it('C7 来源筛选后当前页为空且还有历史，应保留翻页入口', () => {
  const html=renderToStaticMarkup(createElement(MessageList,{messages:[],hasEarlier:true,onLoadEarlier:vi.fn()}));
  expect(html).not.toContain('开始和 Avalon 对话');
  expect(html).toContain('加载更早消息');
});

it('筛选耗尽后显示筛选空态，加载中保留禁用翻页按钮', () => {
  const exhausted=renderToStaticMarkup(createElement(MessageList,{messages:[],filtered:true,hasEarlier:false}));
  expect(exhausted).toContain('该来源的历史已加载完毕');
  expect(exhausted).not.toContain('开始和 Avalon 对话');
  const loading=renderToStaticMarkup(createElement(MessageList,{messages:[],hasEarlier:true,loadingEarlier:true,onLoadEarlier:vi.fn()}));
  expect(loading).toContain('disabled');expect(loading).toContain('正在加载更早消息');
});

it('旧来源只投影展示且保留原件，覆盖别名、sender、缺字段和未知值', async () => {
  const {displaySource,filterBySource,mapHistoryMessages}=await import('./store/reducer');
  for (const [raw,expected] of [
    [{source:'scheduler',task_id:'t'},'task'],[{source:' app '},'desktop'],
    [{sender:'qq:synthetic'},'qq'],[{source:'unknown',sender_id:'feishu:synthetic'},'feishu'],
    [{task_id:'t'},'task'],[{},'desktop'],[{source:'unknown'},'desktop'],
  ] as const) {
    const origin=JSON.parse(JSON.stringify(raw));const before=JSON.stringify(origin);
    const messages=mapHistoryMessages([{role:'user',time:'t',content:'synthetic',meta:origin}],'A','cur');
    expect(displaySource(origin)).toBe(expected);
    expect(filterBySource(messages,expected)).toHaveLength(1);
    expect(JSON.stringify(origin)).toBe(before);
    expect(messages[0]).toMatchObject({origin});
    if(expected==='task') expect(renderToStaticMarkup(createElement(MessageBubble,{message:messages[0]}))).toContain('展开任务内容');
  }
});

it('混合历史附件按原序展示，普通文件不挂载缩略图，旧图优先展示原名', async () => {
  const { mapHistoryMessages } = await import('./store/reducer');
  const [message] = mapHistoryMessages([{
    role: 'user', time: '2026-12-29-09:14:05', content: '',
    meta: {
      source: 'qq', sender_id: 'U1', trust: 'external',
      attachments: [
        { path: 'files/report.pdf' },
        { path: 'image/shot.PNG', observation: '仅作为历史数据' },
        { path: 'legacy/pic.jpg', mime: 'image/jpeg', original_name: '旧图.jpg' },
        { path: 'files/unknown.jpg', mime: 'application/pdf', original_name: '文档.pdf' },
      ],
    },
  }], 'A', 'cur');
  const html = renderToStaticMarkup(createElement(MessageBubble, { message }));
  expect(html).toContain('U1');
  expect(html).toContain('12-29 09:14');
  expect(html).toMatch(/report\.pdf.*打开 shot\.PNG.*打开 旧图\.jpg.*文档\.pdf/);
  expect(html.match(/title="打开 /g)).toHaveLength(2);
  expect(html).not.toMatch(/files\/|image\/|仅作为历史数据/);
});

it('渠道发送者兼容旧前缀，任务缺名称时不展示内部 ID', async () => {
  const { displaySender, mapHistoryMessages } = await import('./store/reducer');
  expect(displaySender({ source: 'feishu', sender_id: 'feishu:ou_a' })).toBe('ou_a');
  expect(displaySender({ source: 'qq', sender: 'qq:U2' })).toBe('U2');
  expect(displaySender({ source: 'qq', sender_id: 'feishu:ou_a' })).toBeUndefined();
  for (const task_name of ['日报', ' ', undefined]) {
    const [message] = mapHistoryMessages([{
      role: 'user', time: 't', content: '提示', meta: { source: 'task', task_id: 'private-id', task_name },
    }], 'A', 'cur');
    const html = renderToStaticMarkup(createElement(MessageBubble, { message }));
    expect(html).toContain(task_name?.trim() || '定时任务');
    expect(html).not.toContain('private-id');
  }
});

it('空正文错误及带附件部分正文只呈现公开说明', () => {
  const error='模型回复未正常结束，以上是部分回复。';
  for(const content of ['', 'SYNTHETIC_PARTIAL']) {
    const html=renderToStaticMarkup(createElement(MessageBubble,{message:{id:'m',role:'assistant',status:'error',content,thought:'',error:error+' INTERNAL_SUFFIX',deliveryAttachments:[{id:'synthetic',name:'synthetic.txt',mime:'text/plain',size:1,kind:'file'}]}}));
    expect(html).toContain(error);expect(html).not.toContain('INTERNAL_SUFFIX');
    expect(html).toContain('synthetic.txt');if(content)expect(html).toContain(content);
  }
});

