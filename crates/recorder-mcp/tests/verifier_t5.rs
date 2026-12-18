use recorder_library::{AudioSource, Finalization, Library, NewRecording, PixelRegion, RecordingId, Transcript, TranscriptSegment};
use recorder_mcp::{AppControl, ControlRequest, PipeControl, Server};
use serde_json::{Value, json};
use std::{cell::RefCell, collections::BTreeMap, fs, hash::{Hash, Hasher, DefaultHasher}, path::{Path, PathBuf}, time::Duration};

const SENTINEL: &str = "PRIVATE-TRANSCRIPT-FIXTURE";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nverifier-pixels";
struct Fixture { root: PathBuf, lib: Library, id: RecordingId, video: PathBuf }
impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("verifier-t5-{}-{name}", std::process::id()));
        let lib = Library::open(&root).unwrap();
        let pending = lib.create_recording(NewRecording { title: "Recorder demo".into(), source: "Fixture window".into(), audio: vec![AudioSource::Microphone, AudioSource::Application] }).unwrap();
        let id = pending.id();
        lib.finalize(id, Finalization { duration: Duration::from_secs(30), encoder: "test".into(), frames_written: 900, frames_dropped: 0 }).unwrap();
        lib.add_screenshot(id, Duration::from_secs(15), PixelRegion { x: 4, y: 7, width: 120, height: 80 }, PNG).unwrap();
        let video = pending.video();
        fs::write(&video, b"verifier fake MP4, only for gate/link tests").unwrap();
        let f = Self { root, lib, id, video };
        f.transcript(vec![segment(9_000, 10_000, AudioSource::Microphone, SENTINEL.into())]);
        f
    }
    fn args(&self) -> Value { json!({"id":self.id.to_string()}) }
    fn transcript(&self, segments: Vec<TranscriptSegment>) { self.lib.write_transcript(self.id, &Transcript { language: Some("en".into()), segments }).unwrap(); }
    fn state(&self) -> BTreeMap<PathBuf, Option<u64>> {
        fn scan(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<u64>>) {
            for entry in fs::read_dir(dir).unwrap().map(Result::unwrap) {
                let path = entry.path();
                let relative = path.strip_prefix(root).unwrap().to_owned();
                if path.is_dir() { out.insert(relative, None); scan(root, &path, out); }
                else { let mut h = DefaultHasher::new(); fs::read(&path).unwrap().hash(&mut h); out.insert(relative, Some(h.finish())); }
            }
        }
        let mut out = BTreeMap::new(); scan(&self.root, &self.root, &mut out); out
    }
}
impl Drop for Fixture { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); } }
fn segment(start_ms:u64,end_ms:u64,source:AudioSource,text:String)->TranscriptSegment { TranscriptSegment {start_ms,end_ms,source,text} }
struct App { approve: bool, calls: RefCell<Vec<ControlRequest>> }
impl App { fn new(approve:bool)->Self { Self { approve, calls: RefCell::new(Vec::new()) } } }
impl AppControl for App { fn request(&self, request:&ControlRequest)->Result<bool,String> { self.calls.borrow_mut().push(request.clone()); Ok(self.approve) } }
fn request(method:&str, params:Value)->Value { json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}) }
fn arguments(name:&str,args:Value)->Value { json!({"name":name,"arguments":args}) }
fn exchange(s:&mut Server<impl AppControl>, line:&str)->Value {
    let mut out = Vec::new(); s.serve(format!("{line}\n").as_bytes(), &mut out).unwrap();
    serde_json::from_slice(&out).unwrap()
}
fn call(s:&mut Server<impl AppControl>, name:&str,args:Value)->Value { exchange(s,&request("tools/call", arguments(name,args)).to_string())["result"].clone() }
fn text(v:&Value)->&str { v["content"][0]["text"].as_str().unwrap() }
fn error_message(v:&Value)->&str { assert_eq!(v["isError"],true,"{v}"); text(v) }
fn no_library_disclosure(v:&Value) { let rendered=v.to_string(); for bad in [SENTINEL,"video.mp4","transcript.json","file:","resource_link","\"type\":\"image\"","verifier-t5-"] { assert!(!rendered.contains(bad), "leaked {bad}: {rendered}"); } }
fn content_cases(f:&Fixture)->[(&'static str,Value);4] { let id=f.id.to_string(); [ ("get_transcript",f.args()), ("get_screenshot",json!({"id":id,"number":1})), ("get_frames",json!({"id":id,"from_ms":0,"to_ms":10_000,"count":8})), ("get_video",f.args()) ] }

#[test]
fn denied_content_and_review_invariants() {
    let f=Fixture::new("gate");
    let beyond=f.lib.create_recording(NewRecording { title:"NOT FINALIZED".into(), source:"Window".into(), audio:vec![] }).unwrap();
    let app=App::new(false);
    let mut s=Server::new(&f.root,&app);
    let before=f.state();
    for (name,args) in content_cases(&f) {
        let r=call(&mut s,name,args); eprintln!("{name} declined: {}",error_message(&r));
        assert!(text(&r).contains("The user declined to share")); no_library_disclosure(&r); assert_eq!(before,f.state());
    }
    let r=call(&mut s,"start_recording",json!({"description":"Do not start this"}));
    assert_eq!(r["structuredContent"]["accepted"],false); assert_eq!(before,f.state());
    assert_eq!(app.calls.borrow().len(),5);
    let list=call(&mut s,"list_recordings",json!({})); no_library_disclosure(&list); assert_eq!(list["structuredContent"]["recordings"].as_array().unwrap().len(),1); assert_eq!(before,f.state());
    let latest=call(&mut s,"get_latest_recording",json!({})); no_library_disclosure(&latest); assert_eq!(latest["structuredContent"]["recording"]["id"],f.id.to_string()); assert_ne!(f.id,beyond.id()); assert_eq!(before,f.state());
    let one=call(&mut s,"get_recording",f.args()); no_library_disclosure(&one); assert_eq!(one["structuredContent"]["recording"]["screenshots"][0],json!({"number":1,"media_time_ms":15000,"region":{"x":4,"y":7,"width":120,"height":80}})); assert_eq!(before,f.state());
    let hit=call(&mut s,"search_recordings",json!({"query":SENTINEL})); no_library_disclosure(&hit); assert_eq!(hit["structuredContent"]["hits"][0]["field"],"transcript"); assert_eq!(hit["structuredContent"]["hits"][0]["media_time_ms"],9000); assert_eq!(before,f.state());
    assert_eq!(app.calls.borrow().len(),5);
    let id=f.id.to_string();
    let rejected=call(&mut s,"save_review",json!({"id":id,"summary":"bad","key_moments":[{"at_ms":30001,"note":"past end"}]})); assert_eq!(error_message(&rejected),"key moment at 30001 ms is after the end of the recording (30000 ms)"); assert_eq!(before,f.state());
    for idx in 1..=2 {
        let files=f.state(); let saved=call(&mut s,"save_review",json!({"id":id,"summary":format!("saved summary {idx}"),"key_moments":[{"at_ms":15000,"note":"screenshot noted"}]}));
        assert_eq!(saved["structuredContent"]["review_number"],idx);
        let after=f.state(); for (old,hash) in &files { assert_eq!(after.get(old),Some(hash)); }
        assert_eq!(after.values().filter(|v|v.is_some()).count(),files.values().filter(|v|v.is_some()).count()+1);
        assert!(saved["structuredContent"]["created_at_ms"].as_u64().unwrap()>0);
    }
    let before=f.state(); let found=call(&mut s,"search_recordings",json!({"query":"saved summary 2"})); assert_eq!(found["structuredContent"]["hits"][0]["snippet"],"saved summary 2"); assert_eq!(before,f.state());
    let approved=App::new(true); let mut a=Server::new(&f.root,&approved);
    let shot=call(&mut a,"get_screenshot",json!({"id":id,"number":1})); assert_eq!(shot["content"][1]["type"],"image"); assert!(text(&shot).contains("00:15.000 (15000 ms); region x=4 y=7 120x80")); assert_eq!(before,f.state());
    let video=call(&mut a,"get_video",f.args()); assert!(video["content"][1]["uri"].as_str().unwrap().ends_with(&format!("/{id}/video.mp4"))); assert_eq!(before,f.state());
    let transcript=call(&mut a,"get_transcript",f.args()); assert!(text(&transcript).contains(SENTINEL)); assert_eq!(before,f.state());
    assert_eq!(approved.calls.borrow().len(),3);
}
#[test]
fn unavailable_control_errors_do_not_disclose_a_local_path() {
    let f=Fixture::new("offline"); let before=f.state();
    let absent_app=f.root.join("ABSENT-APP-FIXTURE.exe");
    let pipe=PipeControl::new(f.root.join("ABSENT-PIPE-FIXTURE").to_string_lossy(),Some(absent_app));
    let mut s=Server::new(&f.root,pipe);
    let mut leaked=Vec::new();
    for (name,args) in content_cases(&f).into_iter().chain([("start_recording",json!({"description":"do not record"}))]) {
        let r=call(&mut s,name,args); let msg=error_message(&r); eprintln!("{name} offline: {msg}");
        assert!(!r.to_string().contains(SENTINEL) && !r.to_string().contains("resource_link") && !r.to_string().contains("\"type\":\"image\""));
        assert_eq!(f.state(),before);
        if msg.contains("ABSENT-APP-FIXTURE.exe") || msg.contains("ABSENT-PIPE-FIXTURE") { leaked.push(name); }
    }
    assert!(leaked.is_empty(),"local path exposed by {leaked:?}");
}

#[test]
fn damaged_metadata_errors_do_not_disclose_a_local_path() {
    let f=Fixture::new("damaged");
    let metadata=f.video.with_file_name("metadata.json"); fs::write(&metadata,b"not json").unwrap(); let before=f.state();
    let app=App::new(false); let mut s=Server::new(&f.root,&app);
    let r=call(&mut s,"get_recording",f.args()); let msg=error_message(&r); eprintln!("corrupt get_recording: {msg}");
    assert_eq!(before,f.state()); assert!(app.calls.borrow().is_empty()); no_library_disclosure(&r);
}

#[test]
fn invalid_inputs_fail_before_approval_or_storage() {
    let f=Fixture::new("validation"); let before=f.state(); let app=App::new(true); let mut s=Server::new(&f.root,&app);
    let id=f.id.to_string();
    let id_cases=[("get_recording",json!({"id":"../outside"})),("get_transcript",json!({"id":""})),("get_video",json!({"id":"abcdef"})),("get_screenshot",json!({"id":"folder/outside","number":1})),("get_frames",json!({"id":"../outside","from_ms":0,"to_ms":10})),("save_review",json!({"id":"../outside","summary":"no"}))];
    for (name,args) in id_cases {
        let r=call(&mut s,name,args); eprintln!("invalid {name}: {}",error_message(&r)); assert!(text(&r).contains("a recording id is 32 lowercase hexadecimal characters")); assert_eq!(before,f.state());
    }
    for (name,args,expected) in [
        ("get_transcript",json!({"id":id,"from_ms":-1}),"`from_ms` must be a non-negative integer (milliseconds)"),
        ("get_transcript",json!({"id":id,"from_ms":7,"to_ms":7}),"`to_ms` must be greater than `from_ms`"),
        ("get_frames",json!({"id":id,"from_ms":0,"to_ms":5,"count":33}),"`count` must be from 1 to 32"),
        ("get_frames",json!({"id":id,"from_ms":0,"to_ms":5,"count":0}),"`count` must be from 1 to 32"),
        ("get_frames",json!({"id":id,"from_ms":60_000_000,"to_ms":60_000_001}),"`from_ms` 60000000 is at or after the end of the recording (30000 ms)"),
        ("search_recordings",json!({"query":"demo","limit":101}),"`limit` must be an integer from 1 to 100"),
    ] {
        let r=call(&mut s,name,args); eprintln!("invalid {name}: {}",error_message(&r)); assert_eq!(text(&r),expected); no_library_disclosure(&r); assert_eq!(before,f.state());
    }
    assert!(app.calls.borrow().is_empty());
}

#[test]
fn huge_ranges_are_rejected_before_authorization() {
    let f=Fixture::new("ranges"); let before=f.state(); let app=App::new(false); let mut s=Server::new(&f.root,&app); let id=f.id.to_string();
    let t=call(&mut s,"get_transcript",json!({"id":id,"from_ms":0,"to_ms":u64::MAX})); assert_eq!(before,f.state());
    let v=call(&mut s,"get_frames",json!({"id":id,"from_ms":0,"to_ms":u64::MAX,"count":1})); assert_eq!(before,f.state());
    eprintln!("oversized transcript and frame responses: {t} | {v}");
    assert!(app.calls.borrow().is_empty(),"out-of-domain ranges went to approval: {:?}",app.calls.borrow());
}

#[test]
fn rejects_undeclared_scoping_argument() {
    let f=Fixture::new("unknown-arg"); let before=f.state(); let app=App::new(false); let mut s=Server::new(&f.root,&app);
    let r=call(&mut s,"get_transcript",json!({"id":f.id.to_string(),"from_msec":10000})); assert_eq!(before,f.state());
    assert!(app.calls.borrow().is_empty(),"unexpected option ignored, {r}");
}

#[test]
fn malformed_jsonrpc_version_cannot_mutate_the_library() {
    let f=Fixture::new("bad-version"); let before=f.state(); let app=App::new(false); let mut s=Server::new(&f.root,&app);
    let mut req=request("tools/call",arguments("save_review",json!({"id":f.id.to_string(),"summary":"must not persist"}))); req["jsonrpc"]=json!("1.0");
    let reply=exchange(&mut s,&req.to_string());
    let after=f.state(); eprintln!("wrong version: {reply}; review delta: {}",f.lib.reviews(f.id).unwrap().len());
    assert_eq!((reply["error"]["code"].as_i64(), after==before),(Some(-32600),true));
}

#[test]
fn oversized_line_is_rejected_and_stream_recovers() {
    let f=Fixture::new("oversized"); let before=f.state(); let app=App::new(false); let mut s=Server::new(&f.root,&app);
    let out=exchange(&mut s,&request("ping",json!({"padding":"x".repeat(1_048_576)})).to_string());
    eprintln!("oversize reply: {out}"); assert_eq!(before,f.state());
    let ping=exchange(&mut s,&request("ping",json!({})).to_string()); assert_eq!(ping["result"]["resultType"],"complete");
    assert!(out["error"]["code"].is_number(),"oversized input accepted: {out}");
}

#[test]
fn transcript_first_segment_respects_page_limit() {
    let f=Fixture::new("long-segment"); f.transcript(vec![segment(0,20_000,AudioSource::Microphone,"spoken content ".repeat(1600))]);
    let before=f.state(); let app=App::new(true); let mut s=Server::new(&f.root,&app);
    let response=call(&mut s,"get_transcript",f.args()); let page:Value=serde_json::from_str(text(&response)).unwrap();
    eprintln!("first segment text response bytes={}, truncated={}",text(&response).len(),page["truncated"]);
    assert_eq!(before,f.state()); assert!(text(&response).len()<=17*1024,"oversized text page: {} bytes",text(&response).len());
}

#[test]
fn transcript_equal_time_paging_makes_progress() {
    let f=Fixture::new("paging");
    let same=|i:usize,source|segment(400,4_000,source,format!("line {i} {}", "different tracks together ".repeat(350)));
    f.transcript(vec![same(1,AudioSource::Microphone),same(2,AudioSource::Application)]);
    let before=f.state(); let app=App::new(true); let mut s=Server::new(&f.root,&app);
    let first=call(&mut s,"get_transcript",f.args()); let first:Value=serde_json::from_str(text(&first)).unwrap();
    assert_eq!(first["truncated"],true); assert_eq!(first["segments"][0]["source"],"microphone");
    let next=call(&mut s,"get_transcript",json!({"id":f.id.to_string(),"from_ms":first["next_from_ms"]})); let next:Value=serde_json::from_str(text(&next)).unwrap();
    eprintln!("cursor={} then {}, sources={} then {}",first["next_from_ms"],next["next_from_ms"],first["segments"][0]["source"],next["segments"][0]["source"]);
    assert_eq!(before,f.state()); assert_eq!(app.calls.borrow().len(),2);
    assert_eq!(next["segments"][0]["source"],"application","next page repeated a previously emitted segment");
}

#[test]
fn stdio_envelope_and_protocol_versions() {
    let f=Fixture::new("protocol"); let before=f.state(); let app=App::new(false); let mut s=Server::new(&f.root,&app);
    let key="io.modelcontextprotocol/protocolVersion";
    let reqs=[request("initialize",json!({"protocolVersion":"2025-06-18","clientInfo":{"name":"verifier"}})).to_string(), request("server/discover",json!({"_meta":{(key):"2026-07-28"}})).to_string(), request("ping",json!({"_meta":{(key):"unknown"}})).to_string(), request("tools/call",arguments("unknown-tool",json!({}))).to_string(), "{not json".to_owned()];
    let mut buf=Vec::new(); s.serve(format!("{}\n",reqs.join("\n")).as_bytes(),&mut buf).unwrap();
    let rows: Vec<Value>=std::str::from_utf8(&buf).unwrap().lines().map(|line|serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows.len(),5); assert!(rows.iter().all(|r| r["jsonrpc"]=="2.0")); assert_eq!(rows[0]["result"]["protocolVersion"],"2025-06-18");
    assert_eq!(rows[1]["result"]["supportedVersions"][0],"2026-07-28");
    for (r,code,msg) in [(&rows[2],-32022,"Unsupported protocol version"),(&rows[3],-32602,"Unknown tool: unknown-tool"),(&rows[4],-32700,"Parse error: key must be a string at line 1 column 2")] {
        eprintln!("stdio error: {}",r["error"]); assert_eq!(r["error"]["code"],code); assert_eq!(r["error"]["message"],msg); no_library_disclosure(r);
    }
    assert!(app.calls.borrow().is_empty()); assert_eq!(before,f.state());
}
