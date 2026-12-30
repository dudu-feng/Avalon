//! 单连接命令复用。回执等待不阻塞读帧；超时请求在本连接内永久冻结。
use super::{handler, proto, Runtime};
use crate::{
    channel::{ChannelStatus, StatusCell},
    engine::Engine,
};
use anyhow::{bail, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{atomic::Ordering, Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{timeout, Instant},
};
use tokio_tungstenite::tungstenite::Message;

const RECEIPT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) type Check = Arc<dyn Fn() -> Result<()> + Send + Sync>;
type AuthorizationTicket = watch::Receiver<bool>;

#[derive(Debug, thiserror::Error)]
pub(super) enum SendError {
    #[error("企业微信请求尚未发送，连接或授权不可用")]
    NotSent,
    #[error("企业微信已拒绝消息，错误码 {0}")]
    Rejected(i64),
    #[error("企业微信素材上传失败或回执无效，附件未发送")]
    Upload,
    #[error("等待企业微信刷新额度")]
    Throttled,
    #[error("企业微信消息送达未确认，请检查聊天记录，勿自动重发")]
    Unknown,
}

/// 保守按每次提交计额，跨重连和同配置重启保留。
#[derive(Default)]
pub(crate) struct Rates(Mutex<HashMap<String, VecDeque<Instant>>>);
impl Rates {
    pub(super) fn reserve(&self, key: &str, final_frame: bool) -> Option<Duration> {
        let now = Instant::now();
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let q = all.entry(key.into()).or_default();
        while q
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(3600))
        {
            q.pop_front();
        }
        let minute: Vec<_> = q
            .iter()
            .filter(|t| now.duration_since(**t) < Duration::from_secs(60))
            .copied()
            .collect();
        let (short, long) = if final_frame { (30, 1000) } else { (28, 980) };
        let delay1 = if minute.len() >= short {
            Some(minute[minute.len() - short] + Duration::from_secs(60))
        } else {
            None
        };
        let delay2 = if q.len() >= long {
            Some(q[q.len() - long] + Duration::from_secs(3600))
        } else {
            None
        };
        if let Some(until) = delay1.into_iter().chain(delay2).max() {
            return Some(until.saturating_duration_since(now) + Duration::from_millis(5));
        }
        q.push_back(now);
        None
    }
}

pub(super) struct Request {
    pub(super) frame: Value,
    pub(super) reply: oneshot::Sender<Result<Value, SendError>>,
    check: Check,
}
#[derive(Clone, Copy)]
enum Submission {
    Queued,
    Started(Instant),
    Cancelled,
}
struct Pending {
    reply: oneshot::Sender<Result<Value, SendError>>,
    submission: Arc<Mutex<Submission>>,
}
struct Outgoing {
    key: String,
    frame: Value,
    check: Check,
    submission: Arc<Mutex<Submission>>,
}
enum WriterEvent {
    NotSent(String),
    Broken,
}

/// 唯一写任务可以等待背压；接收与回执计时始终在独立任务里运行。
async fn writer<S>(
    mut sink: S,
    mut data: mpsc::Receiver<Outgoing>,
    mut control: mpsc::Receiver<Message>,
    events: mpsc::Sender<WriterEvent>,
    mut stop: watch::Receiver<bool>,
) where
    S: futures_util::Sink<Message> + Unpin,
{
    loop {
        tokio::select! {
            biased;
            _=stop.changed()=>break,
            Some(frame)=control.recv()=>{
                let sent=tokio::select! { _=stop.changed()=>break, r=timeout(RECEIPT_TIMEOUT,sink.send(frame))=>r };
                if !matches!(sent,Ok(Ok(()))) { let _=events.send(WriterEvent::Broken).await; break; }
            },
            Some(out)=data.recv()=>{
                let accepted={
                    let mut state=out.submission.lock().unwrap_or_else(|e|e.into_inner());
                    if matches!(*state, Submission::Queued) && (out.check)().is_ok() {
                        *state=Submission::Started(Instant::now()); true
                    } else { *state=Submission::Cancelled; false }
                };
                if !accepted { let _=events.send(WriterEvent::NotSent(out.key)).await; continue; }
                let sent=tokio::select! { _=stop.changed()=>break, r=timeout(RECEIPT_TIMEOUT,sink.send(Message::Text(out.frame.to_string().into())))=>r };
                if !matches!(sent,Ok(Ok(()))) {let _=events.send(WriterEvent::Broken).await;break;}
            }
        }
    }
    let _ = timeout(Duration::from_secs(1), sink.close()).await;
}
/// 授权在读到回调时固定，排队期间重新绑定不能让旧消息取得新票据。
pub(super) struct IncomingMessage {
    pub message: proto::Incoming,
    pub client: Client,
    pub authorization: Option<AuthorizationTicket>,
}

#[derive(Clone)]
pub(super) struct Client {
    tx: mpsc::Sender<Request>,
    live: watch::Receiver<bool>,
}
impl Client {
    #[cfg(test)]
    pub(super) fn test_channel() -> (Self, mpsc::Receiver<Request>, watch::Sender<bool>) {
        let (tx, rx) = mpsc::channel(32);
        let (alive, live) = watch::channel(true);
        (Self { tx, live }, rx, alive)
    }
    pub fn is_live(&self) -> bool {
        *self.live.borrow()
    }
    pub async fn send(&self, frame: Value, check: Check) -> Result<(), SendError> {
        self.request(frame, check).await.map(|_| ())
    }
    pub(super) async fn request(&self, frame: Value, check: Check) -> Result<Value, SendError> {
        if !self.is_live() || check().is_err() {
            return Err(SendError::NotSent);
        }
        // 等待方取消时，仍在排队的上传分片或消息不可继续写入连接。
        let active = Arc::new(());
        let pending = Arc::downgrade(&active);
        let check: Check = Arc::new(move || {
            anyhow::ensure!(pending.upgrade().is_some(), "本次发送已取消");
            check()
        });
        let (reply, rx) = oneshot::channel();
        self.tx
            .try_send(Request {
                frame,
                reply,
                check,
            })
            .map_err(|_| SendError::NotSent)?;
        rx.await.unwrap_or(Err(SendError::Unknown))
    }
}

/// 一个回调的回复出口。只在该连接代次可用；不能迁移到重连后的连接。
#[derive(Clone)]
pub(super) struct Reply {
    pub client: Client,
    runtime: Arc<Runtime>,
    pub req_id: String,
    route: proto::Route,
    authorization_required: bool,
    revocation: Option<watch::Receiver<bool>>,
    expires: Instant,
}
impl Reply {
    pub fn new(
        client: Client,
        runtime: Arc<Runtime>,
        req_id: String,
        route: proto::Route,
        authorization_required: bool,
    ) -> Self {
        let revocation = authorization_required.then(|| runtime.cancel_receiver());
        Self {
            client,
            runtime,
            req_id,
            route,
            authorization_required,
            revocation,
            expires: Instant::now() + Duration::from_secs(24 * 3600),
        }
    }
    pub fn with_revocation(mut self, receiver: watch::Receiver<bool>) -> Self {
        self.revocation = Some(receiver);
        self
    }
    pub fn show_thinking(&self) -> bool {
        self.authorization_required
            && self.runtime.show_thinking.load(Ordering::Acquire)
            && self
                .runtime
                .contacts
                .is_wecom_owner(&self.runtime.config.bot_id, &self.route.user_id)
    }
    pub(super) async fn send_attachment(
        &self,
        file: &crate::file::DesktopAttachment,
        bytes: &[u8],
        enabled: Check,
    ) -> Result<(), SendError> {
        let reply = self.clone();
        let check: Check = Arc::new(move || {
            enabled()?;
            reply.runtime.instance.ensure_current()?;
            let ticket = reply
                .revocation
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("缺少授权"))?;
            reply.runtime.check_ticket(&reply.route, ticket)?;
            anyhow::ensure!(
                Instant::now() < reply.expires
                    && reply
                        .runtime
                        .contacts
                        .is_wecom_owner(&reply.runtime.config.bot_id, &reply.route.user_id),
                "企微主人授权已失效"
            );
            Ok(())
        });
        let body = super::upload::upload(&self.client, file, bytes, check.clone()).await?;
        if self
            .runtime
            .rates
            .reserve(&self.route.key(&self.runtime.config.bot_id), true)
            .is_some()
        {
            return Err(SendError::Throttled);
        }
        self.client
            .send(
                proto::command("aibot_respond_msg", &self.req_id, body),
                check,
            )
            .await
    }
    pub async fn send(&self, body: Value, final_frame: bool) -> Result<(), SendError> {
        self.send_before(body, final_frame, self.expires).await
    }
    async fn send_before(
        &self,
        body: Value,
        final_frame: bool,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let runtime = self.runtime.clone();
        let route = self.route.clone();
        let required = self.authorization_required;
        let generation = self.revocation.clone();
        let check: Check = Arc::new(move || {
            if Instant::now() >= deadline {
                bail!("回复窗口已结束");
            }
            runtime.instance.ensure_current()?;
            if required {
                let Some(ticket) = &generation else {
                    bail!("企微缺少授权");
                };
                runtime.check_ticket(&route, ticket)?;
            }
            Ok(())
        });
        let mut revoked = self.revocation.clone();
        let key = self.route.key(&self.runtime.config.bot_id);
        loop {
            if check().is_err() || !self.client.is_live() || Instant::now() >= self.expires {
                return Err(SendError::NotSent);
            }
            match self.runtime.rates.reserve(&key, final_frame) {
                None => break,
                Some(_) if !final_frame => return Err(SendError::Throttled),
                Some(delay) => {
                    let mut cancel = self.runtime.instance.cancelled();
                    let mut live = self.client.live.clone();
                    let wait = delay.min(
                        deadline
                            .min(self.expires)
                            .saturating_duration_since(Instant::now()),
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {},
                        _ = cancel.changed() => return Err(SendError::NotSent),
                        _ = live.changed() => return Err(SendError::NotSent),
                        _ = async {
                            if let Some(ticket) = &mut revoked { let _ = ticket.changed().await; }
                        }, if self.revocation.is_some() => return Err(SendError::NotSent),
                    }
                }
            }
        }
        self.client
            .send(
                proto::command("aibot_respond_msg", &self.req_id, body),
                check,
            )
            .await
    }
    pub async fn stream(&self, id: &str, text: &str, finish: bool) -> Result<(), SendError> {
        let frame = proto::stream(&self.req_id, id, text, finish);
        self.send(frame["body"].clone(), finish).await
    }
    pub async fn stream_before(
        &self,
        id: &str,
        text: &str,
        finish: bool,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let frame = proto::stream(&self.req_id, id, text, finish);
        self.send_before(frame["body"].clone(), finish, deadline.min(self.expires))
            .await
    }
    pub async fn markdown(&self, text: &str) -> Result<(), SendError> {
        self.send(
            json!({"msgtype":"markdown","markdown":{"content":text}}),
            true,
        )
        .await
    }
}

pub(super) async fn run(runtime: Arc<Runtime>, engine: Arc<Engine>, status: Arc<StatusCell>) {
    let mut retry = 0u32;
    loop {
        if !runtime.instance.is_current() {
            break;
        }
        let (incoming, mut messages) = mpsc::channel::<IncomingMessage>(16);
        let worker_runtime = runtime.clone();
        let worker_engine = engine.clone();
        let worker = tokio::spawn(async move {
            while let Some(message) = messages.recv().await {
                handler::receive(worker_runtime.clone(), worker_engine.clone(), message).await;
            }
        });
        let result = connection(proto::ENDPOINT, runtime.clone(), status.clone(), incoming).await;
        worker.abort();
        runtime.online.store(false, Ordering::Release);
        if !runtime.instance.is_current() {
            break;
        }
        match result {
            Err(ConnectionError::Fatal(message)) => {
                status.set(ChannelStatus::Error {
                    message: message.into(),
                });
                break;
            }
            _ => {
                status.set(ChannelStatus::Reconnecting);
            }
        }
        retry = (retry + 1).min(6);
        let delay =
            Duration::from_millis((1000u64 << retry).min(60_000) + rand::random_range(0..500));
        let mut cancel = runtime.instance.cancelled();
        tokio::select! { _=tokio::time::sleep(delay)=>{}, _=cancel.changed()=>break }
    }
}

enum ConnectionError {
    Temporary,
    Fatal(&'static str),
}
impl From<tokio_tungstenite::tungstenite::Error> for ConnectionError {
    fn from(_: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::Temporary
    }
}

async fn connection(
    url: &str,
    runtime: Arc<Runtime>,
    status: Arc<StatusCell>,
    incoming: mpsc::Sender<IncomingMessage>,
) -> Result<(), ConnectionError> {
    let mut cancel = runtime.instance.cancelled();
    let connect = timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(url),
    );
    let (mut socket, _) = tokio::select! { biased;_=cancel.changed()=>return Ok(()), c=connect=>c.map_err(|_|ConnectionError::Temporary)?? };
    let subscribe = Engine::new_run_id("wecom_subscribe");
    let frame = proto::command(
        "aibot_subscribe",
        &subscribe,
        json!({"bot_id":runtime.config.bot_id,"secret":runtime.config.secret}),
    );
    timeout(
        RECEIPT_TIMEOUT,
        socket.send(Message::Text(frame.to_string().into())),
    )
    .await
    .map_err(|_| ConnectionError::Temporary)??;
    let auth = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(s))) => {
                    let f: Value =
                        serde_json::from_str(&s).map_err(|_| ConnectionError::Temporary)?;
                    if f["headers"]["req_id"] == subscribe && f.get("cmd").is_none() {
                        return match f["errcode"].as_i64() {
                            Some(0) => Ok(()),
                            Some(_) => Err(ConnectionError::Fatal(
                                "企业微信订阅被拒绝，请检查 Bot ID 和 Secret",
                            )),
                            None => Err(ConnectionError::Temporary),
                        };
                    }
                }
                Some(Ok(Message::Ping(p))) => socket.send(Message::Pong(p)).await?,
                _ => return Err(ConnectionError::Temporary),
            }
        }
    };
    tokio::select! { biased; _=cancel.changed()=>{let _=timeout(Duration::from_secs(1),socket.close(None)).await;return Ok(());}, a=timeout(RECEIPT_TIMEOUT,auth)=>a.map_err(|_|ConnectionError::Temporary)?? }
    transport(socket, runtime, status, incoming).await
}

async fn transport<S>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    runtime: Arc<Runtime>,
    status: Arc<StatusCell>,
    incoming: mpsc::Sender<IncomingMessage>,
) -> Result<(), ConnectionError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut cancel = runtime.instance.cancelled();
    runtime
        .instance
        .ensure_current()
        .map_err(|_| ConnectionError::Temporary)?;
    let (tx, mut rx) = mpsc::channel::<Request>(32);
    let (alive, live) = watch::channel(true);
    // 仅认证成功的 transport 持有强引用，旧连接退出无需清除新连接的槽位。
    let client = Arc::new(Client { tx, live });
    *runtime.client.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&client);
    runtime.online.store(true, Ordering::Release);
    status.set(ChannelStatus::Running);
    let mut pending: HashMap<String, Pending> = HashMap::new();
    let mut frozen = HashSet::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut next_ping = Instant::now() + Duration::from_secs(30);
    let mut ping: Option<(String, Instant)> = None;
    let (sink, mut source) = socket.split();
    let (out_tx, out_rx) = mpsc::channel(32);
    let (control_tx, control_rx) = mpsc::channel(8);
    let (writer_events, mut written) = mpsc::channel(64);
    let (writer_stop, writer_cancel) = watch::channel(false);
    let writing = tokio::spawn(writer(
        sink,
        out_rx,
        control_rx,
        writer_events,
        writer_cancel,
    ));
    let result = loop {
        tokio::select! {
            _=cancel.changed()=>break Ok(()),
            Some(event)=written.recv()=>match event {
                WriterEvent::Broken=>break Err(ConnectionError::Temporary),
                WriterEvent::NotSent(key)=>{if let Some(p)=pending.remove(&key){let _=p.reply.send(Err(SendError::NotSent));}},
            },
            frame=source.next()=>match frame {
                Some(Ok(Message::Text(s)))=>{
                    if s.len()>256*1024 {break Err(ConnectionError::Temporary);}
                    let Ok(frame)=serde_json::from_str::<Value>(&s) else {continue;};
                    if let Some(cmd)=frame["cmd"].as_str() {
                        if cmd=="aibot_event_callback" && frame["body"]["aibotid"]==runtime.config.bot_id && frame["body"]["event"]["eventtype"]=="disconnected_event" {
                            status.set(ChannelStatus::Error{message:"机器人已在其他位置连接，请手动重新连接以接管".into()});
                            runtime.shutdown();
                            break Err(ConnectionError::Fatal("机器人已在其他位置连接，请手动重新连接以接管"));
                        }
                        if cmd=="aibot_msg_callback" {
                            let Some(message)=proto::Incoming::parse(&frame,&runtime.config.bot_id) else {continue;};
                            let pairing=message.text.trim().starts_with("/bind ") && runtime.binding().code.is_some();
                            let authorization=if pairing { None } else {
                                match runtime.capture_authorization(&message.route) {
                                    Ok(ticket)=>Some(ticket),
                                    Err(_)=>continue,
                                }
                            };
                            if incoming.try_send(IncomingMessage{message,client:(*client).clone(),authorization}).is_err() {
                            status.set(ChannelStatus::Error{message:"企业微信接收队列已满，未处理的消息请稍后重发，再手动连接".into()});
                            runtime.shutdown();
                            break Err(ConnectionError::Fatal("企业微信接收队列已满，未处理的消息请稍后重发，再手动连接"));
                            }
                        }
                    } else if let (Some(req),Some(code))=(frame["headers"]["req_id"].as_str(),frame["errcode"].as_i64()) {
                        if ping.as_ref().is_some_and(|(id,_)|id==req) {if code!=0 {break Err(ConnectionError::Temporary);}ping=None;}
                        else if let Some(p)=pending.remove(req) {let _=p.reply.send(if code==0 {Ok(frame["body"].clone())}else{Err(SendError::Rejected(code))});}
                    }
                }
                Some(Ok(Message::Ping(p)))=>{if control_tx.try_send(Message::Pong(p)).is_err(){break Err(ConnectionError::Temporary);}},
                Some(Ok(Message::Close(_)))|None|Some(Err(_))=>break Err(ConnectionError::Temporary),
                _=>{},
            },
            Some(request)=rx.recv()=>{
                let key=request.frame["headers"]["req_id"].as_str().unwrap_or("").to_owned();
                if key.is_empty() || frozen.contains(&key) || pending.contains_key(&key) || (request.check)().is_err() {
                    let _=request.reply.send(Err(SendError::NotSent));continue;
                }
                let submission=Arc::new(Mutex::new(Submission::Queued));
                pending.insert(key.clone(),Pending{reply:request.reply,submission:submission.clone()});
                let out=Outgoing{key:key.clone(),frame:request.frame,check:request.check,submission};
                if out_tx.try_send(out).is_err() {if let Some(p)=pending.remove(&key){let _=p.reply.send(Err(SendError::NotSent));}}
            },
            _=tick.tick()=>{
                let now=Instant::now();
                let expired:Vec<_>=pending.iter().filter(|(_,p)|matches!(*p.submission.lock().unwrap_or_else(|e|e.into_inner()),Submission::Started(t) if t+RECEIPT_TIMEOUT<=now)).map(|(k,_)|k.clone()).collect();
                for key in expired {if let Some(p)=pending.remove(&key){*p.submission.lock().unwrap_or_else(|e|e.into_inner())=Submission::Cancelled;let _=p.reply.send(Err(SendError::Unknown));frozen.insert(key);}}
                if ping.as_ref().is_some_and(|(_,until)|*until<=now){break Err(ConnectionError::Temporary);}
                if now>=next_ping && ping.is_none(){
                    let id=Engine::new_run_id("wecom_ping");
                    if control_tx.try_send(Message::Text(proto::command("ping",&id,json!({})).to_string().into())).is_err(){break Err(ConnectionError::Temporary);}
                    ping=Some((id,now+RECEIPT_TIMEOUT));next_ping=now+Duration::from_secs(30);
                }
            }
        }
    };
    alive.send_replace(false);
    runtime.online.store(false, Ordering::Release);
    for (_, p) in pending {
        let outcome = {
            let mut submission = p.submission.lock().unwrap_or_else(|e| e.into_inner());
            let out = if matches!(*submission, Submission::Started(_)) {
                SendError::Unknown
            } else {
                SendError::NotSent
            };
            *submission = Submission::Cancelled;
            out
        };
        let _ = p.reply.send(Err(outcome));
    }
    rx.close();
    while let Ok(r) = rx.try_recv() {
        let _ = r.reply.send(Err(SendError::NotSent));
    }
    drop(incoming);
    writer_stop.send_replace(true);
    let _ = writing.await;

    result
}

#[cfg(test)]
#[path = "ws_tests.rs"]
mod network_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rate_limit_reserves_terminal_capacity_across_clones() {
        let rates = Arc::new(Rates::default());
        for _ in 0..28 {
            assert!(rates.reserve("bot/user", false).is_none());
        }
        assert!(rates.reserve("bot/user", false).is_some());
        assert!(rates.reserve("bot/user", true).is_none());
        assert!(rates.reserve("bot/user", true).is_none());
        assert!(rates.reserve("bot/user", true).is_some());
        assert!(rates.reserve("other/user", false).is_none());
    }
}
