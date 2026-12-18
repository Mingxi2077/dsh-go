use dsh_agents::drivers::{AgentDriver, Control, Spec, claude::Claude, codex::Pool};
use serde_json::{Value, json};
use tokio::{
    process::Command,
    sync::mpsc,
    time::{Duration, timeout},
};
fn fixture(backend: &str, script: &str) -> Spec {
    Spec {
        program: "node".into(),
        args: vec!["-e".into(), script.into(), "--".into()],
        cwd: std::env::current_dir().unwrap(),
        backend: backend.into(),
        mode: None,
        mcp: None,
        environment: Default::default(),
        resume: None,
    }
}
#[tokio::test]
async fn codex_shared_transport_interleaved() {
    let spec = fixture(
        "codex",
        r#"
const send=v=>console.log(JSON.stringify(v));let next=0;
require('readline').createInterface({input:process.stdin}).on('line',line=>{
 const {id,method,params}=JSON.parse(line);if(method==='initialized')return;
 if(method==='initialize')return send({id,result:{}});
 if(method==='thread/start')return send({id,result:{thread:{id:`${process.pid}/${++next}`}}});
 if(method==='turn/start'){
 const threadId=params.threadId,turnId='t'+id;send({id,result:{turn:{id:turnId}}});
 send({method:'item/agentMessage/delta',params:{threadId,turnId,delta:params.input[0].text+params.effort}});
 send({method:'turn/completed',params:{threadId,turn:{id:turnId,status:'completed'}}});
 }});"#,
    );
    let pool = Pool::default();
    let mut a = pool.lease(spec.clone()).await.unwrap();
    let mut b = pool.lease(spec).await.unwrap();
    assert_ne!(a.id(), b.id());
    assert_eq!(a.id().split('/').next(), b.id().split('/').next());
    async fn run(driver: &mut impl AgentDriver, text: &str) {
        let (_tx, mut rx) = mpsc::unbounded_channel();
        let (out, mut events) = mpsc::unbounded_channel();
        let result = driver
            .turn(json!({"text":text,"effort":"high"}), &mut rx, &out)
            .await
            .unwrap();
        assert_eq!(result, "completed");
        assert_eq!(events.recv().await.unwrap()["type"], "driver.accepted");
        assert_eq!(
            events.recv().await.unwrap()["delta"]["text"],
            format!("{text}high")
        );
    }
    timeout(Duration::from_secs(4), async {
        tokio::join!(run(&mut a, "one"), run(&mut b, "two"));
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn claude_permission_and_mcp() {
    let mut spec = fixture(
        "claude",
        r#"
const send=v=>console.log(JSON.stringify(v));if(!process.argv.includes('--mcp-config'))process.exit(1);
require('readline').createInterface({input:process.stdin}).on('line',line=>{const m=JSON.parse(line);
 if(m.type==='user')return send({type:'control_request',request_id:'p',request:{tool_name:'sample',input:{n:4}}});
 if(m.response.response.updatedInput.n!==4)process.exit(1);
 send({type:'stream_event',event:{delta:{type:'text_delta',text:'ok'}}});send({type:'result',is_error:false});});"#,
    );
    spec.mcp = Some(json!({"command":"peers-mcp","args":["fixture"]}));
    let mut driver = Claude::new(spec);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (out, mut stream) = mpsc::unbounded_channel();
    let turn = driver.turn(json!({"text":"hi"}), &mut rx, &out);
    let approve = async {
        assert_eq!(stream.recv().await.unwrap()["type"], "driver.accepted");
        assert_eq!(stream.recv().await.unwrap()["request"]["requestId"], "p");
        tx.send(Control::Answer("p".into(), json!({"kind":"allow-once"})))
            .unwrap();
        assert_eq!(stream.recv().await.unwrap()["delta"]["text"], "ok");
    };
    timeout(Duration::from_secs(5), async {
        let (result, _) = tokio::join!(turn, approve);
        assert_eq!(result.unwrap(), "completed")
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn isolated_installer_deadlines() {
    let mut ids = vec![];
    for (script, ms, ok) in [
        ("setInterval(()=>{},1000)", 200, false),
        ("console.log('done')", 3000, true),
    ] {
        let mut cmd = Command::new("node");
        cmd.args(["-e", script]);
        let tx = std::sync::Mutex::new(vec![]);
        let reply = dsh_agents::install::run(&mut cmd, Duration::from_millis(ms), |e: Value| {
            tx.lock().unwrap().push(e)
        })
        .await
        .unwrap();
        assert_eq!(reply["ok"], ok);
        let events = tx.into_inner().unwrap();
        ids.push(events[0]["installId"].clone());
        assert_eq!(
            events.last().unwrap()["stage"],
            if ok { "complete" } else { "failed" }
        )
    }
    assert_ne!(ids[0], ids[1]);
}

#[tokio::test]
async fn codex_mode_is_sent_and_only_acknowledged_after_rpc_success() {
    let mut spec = fixture(
        "codex",
        r#"
const send=v=>console.log(JSON.stringify(v));
require('readline').createInterface({input:process.stdin}).on('line',line=>{
 const {id,method,params}=JSON.parse(line);
 const result=result=>send({id,result});
 const error=message=>send({id,error:{code:-32000,message}});
 if(method==='initialize') return params.capabilities?.experimentalApi===true ? result({}) : error('experimental API opt-in required');
 if(method==='thread/start') {
   if(params.sandbox!=='workspace-write'||params.approvalPolicy!=='on-request')return error('incorrect thread policy');
   return result({thread:{id:'t'}});
 }
 if(method==='thread/settings/update') {
   if(params.sandboxPolicy.type==='readOnly')return error('unsupported by fixture');
   if(params.sandboxPolicy.type!=='dangerFullAccess'||params.approvalPolicy!=='never')return error('incorrect settings policy');
   return result({});
 }
 if(method==='turn/start') {
   result({turn:{id:'u'}});
   send({method:'item/agentMessage/delta',params:{threadId:'t',turnId:'u',delta:JSON.stringify(params)}});
   send({method:'turn/completed',params:{threadId:'t',turn:{id:'u',status:'completed'}}});
 }
});"#,
    );
    spec.mode = Some("default".into());
    let cwd = spec.cwd.clone();
    let pool = Pool::default();
    timeout(Duration::from_secs(5), async {
        let mut lease = pool.lease(spec).await.unwrap();
        let controls = lease.codex_controls().unwrap();
        use dsh_agents::AgentOp::Mode;
        assert_eq!(controls.command(Mode, &json!({"mode":"bypassPermissions"})).await.unwrap(), json!({"mode":"full-access"}));
        assert!(controls.command(Mode, &json!({"mode":"read-only"})).await.is_err());
        assert_eq!(controls.command(Mode, &json!({"mode":"plan"})).await.unwrap_err().code,"unsupported");
        for (mode, approval, policy) in [
            ("default", "on-request", json!({"type":"workspaceWrite","writableRoots":[cwd],"networkAccess":false,"excludeTmpdirEnvVar":false,"excludeSlashTmp":false})),
            ("bypassPermissions", "never", json!({"type":"dangerFullAccess"})),
        ] {
            let (_tx, mut rx) = mpsc::unbounded_channel();
            let (out, mut events) = mpsc::unbounded_channel();
            assert_eq!(lease.turn(json!({"text":"fixture","mode":mode}), &mut rx, &out).await.unwrap(), "completed");
            assert_eq!(events.recv().await.unwrap()["type"], "driver.accepted");
            let event = events.recv().await.unwrap();
            let params: Value = serde_json::from_str(event["delta"]["text"].as_str().unwrap()).unwrap();
            assert_eq!(params["approvalPolicy"], approval);
            assert_eq!(params["sandboxPolicy"], policy);
        }
    }).await.unwrap();
}

#[tokio::test]
async fn codex_catalog_lists_existing_threads_and_previews_without_opening() {
    let spec = fixture(
        "codex",
        r#"
require('readline').createInterface({input:process.stdin}).on('line', line => {
  const {id,method,params} = JSON.parse(line);
  const result = result => console.log(JSON.stringify({id,result}));
  const error = message => console.log(JSON.stringify({id,error:{code:-32600,message}}));
  switch (method) {
    case 'initialize': return result({});
    case 'initialized': return;
    case 'thread/list':
      if (params.cwd !== 'fixture' || params.archived) return error('bad scope');
      if (params.cursor === 'second') return result({data:[{id:'old',cwd:'fixture',name:'Earlier',createdAt:10}],nextCursor:null});
      return result({data:[{id:'saved',cwd:'fixture',name:'  Existing  ',model:'fixture-model',createdAt:100,updatedAt:110,recencyAt:120}, {id:'transient',ephemeral:true}],nextCursor:'second'});
    case 'thread/read':
      if (params.threadId !== 'saved') return error('thread not found');
      if (params.includeTurns !== true) return error('turns required');
      return result({thread:{createdAt:100,turns:[1,2,3].map(n=>({items:[
        {type:'userMessage',id:'u'+n,content:[{type:'text',text:'question '+n}]},
        {type:'commandExecution',id:'c'+n,command:'echo '+n,status:'completed',aggregatedOutput:'output '+n},
        {type:'agentMessage',id:'a'+n,text:'reply '+n}
      ]}))}});
    default: error('catalog must not open threads');
  }
});"#,
    );
    let pool = Pool::default();
    assert_eq!(
        pool.sessions(&spec, Some("fixture")).await.unwrap(),
        json!([
            {"id":"saved","title":"Existing","model":"fixture-model","cwd":"fixture","createdAt":100000,"updatedAt":120000},
            {"id":"old","title":"Earlier","cwd":"fixture","createdAt":10000,"updatedAt":10000}
        ])
    );
    for (limit, first, count, earlier) in [
        (1, 3, 4, true),
        (7, 3, 4, true),
        (8, 2, 8, true),
        (12, 1, 12, false),
    ] {
        let preview = pool.preview(&spec, "saved", limit).await.unwrap();
        assert_eq!(preview["hasEarlier"], earlier);
        let events = preview["events"].as_array().unwrap();
        assert_eq!(events.len(), count);
        for (n, turn) in (first..=3).zip(events.as_chunks::<4>().0) {
            assert_eq!(turn[0]["type"], "user.message");
            assert_eq!(turn[0]["anchor"], format!("u{n}"));
            assert_eq!(turn[1]["type"], "tool.call");
            assert_eq!(turn[2]["type"], "tool.result");
            assert_eq!(turn[1]["callId"], format!("c{n}"));
            assert_eq!(turn[2]["callId"], turn[1]["callId"]);
            assert_eq!(turn[2]["text"], format!("output {n}"));
            assert_eq!(turn[3]["type"], "assistant.message");
            assert!(turn.iter().all(|event| event["turn"] == n));
        }
    }
    assert_eq!(
        pool.preview(&spec, "missing", 10).await.unwrap(),
        Value::Null
    );
}
