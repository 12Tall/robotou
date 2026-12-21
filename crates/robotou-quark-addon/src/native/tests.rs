use super::*;
use std::sync::Mutex;
use ureq::{
    http::{Request, Response},
    middleware::{Middleware, MiddlewareNext},
    Body, SendBody,
};

struct Script(Mutex<std::collections::VecDeque<(&'static str, Value, Value)>>);
impl Middleware for Script {
    fn handle(
        &self,
        req: Request<SendBody>,
        _: MiddlewareNext,
    ) -> std::result::Result<Response<Body>, ureq::Error> {
        let (path, expected, data) = self.0.lock().unwrap().pop_front().unwrap();
        assert_eq!(req.uri().path(), path);
        if path.starts_with("/open/") {
            assert_eq!(req.uri().host(), Some("open-api-drive.quark.cn"));
            assert_eq!(req.headers()["x-pan-client-id"], "example");
            assert_eq!(req.headers()["x-pan-token"].len(), 64);
            assert_eq!(req.method(), "POST");
            let body: Value = serde_json::from_reader(req.into_body().into_reader()).unwrap();
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(&body[key], value)
            }
            let out = json!({"status":0,"errno":0,"data":data});
            Ok(Response::new(Body::builder().data(out.to_string())))
        } else {
            assert!(req.headers().get("x-pan-token").is_none());
            if req.method() == "PUT" {
                assert!(req.headers().get("cookie").is_none());
                assert_eq!(req.headers()["authorization"], "part");
                let mut content = String::new();
                req.into_body()
                    .into_reader()
                    .read_to_string(&mut content)
                    .unwrap();
                assert_eq!(expected, content);
                Ok(Response::builder()
                    .header("etag", "\"ok\"")
                    .body(Body::builder().data(""))
                    .unwrap())
            } else {
                assert!(req.headers().get("cookie").is_some());
                Ok(Response::new(Body::builder().data("abc")))
            }
        }
    }
}

fn client(script: Vec<(&'static str, Value, Value)>) -> Client {
    Client {
        id: "example".into(),
        token: Some(Zeroizing::new("fixture".into())),
        signing: Zeroizing::new("fixture".into()),
        http: ureq::Agent::config_builder()
            .middleware(Script(Mutex::new(script.into())))
            .build()
            .into(),
    }
}
fn end() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

#[test]
fn authorization_requires_matching_state_and_unique_code() {
    assert_eq!(
        callback(
            "GET /quark/callback?state=state&code=ABC%2B HTTP/1.1",
            "state"
        )
        .as_deref(),
        Some("ABC+")
    );
    for query in [
        "state=other&code=1",
        "state=state",
        "code=x",
        "state=state&code=x&code=y",
        "state=state&code=",
    ] {
        assert!(callback(&format!("GET /quark/callback?{query} HTTP/1.1"), "state").is_none());
    }
}
#[test]
fn data_transfers_only_accept_expected_https_origins() {
    for url in [
        "http://cdn.quark.cn",
        "https://quark.cn.invalid",
        "https://other.invalid",
        "https://a@cdn.quark.cn",
        "https://127.0.0.1",
    ] {
        assert!(endpoint(url, false).is_err());
        assert!(endpoint(url, true).is_err());
    }
    assert!(endpoint("https://bucket.aliyuncs.com/file", false).is_err());
}
#[test]
fn list_reuses_structured_cursor_and_rejects_a_cycle() {
    let cursor = json!({"version":1,"token":"next"});
    let page = json!({"last_page":false,"file_list":[{"fid":"a"}],"next_query_cursor":cursor});
    let first = (
        "/open/v1/file/list",
        json!({"parent_fid":"0"}),
        page.clone(),
    );
    let second = (
        "/open/v1/file/list",
        json!({"query_cursor":cursor}),
        json!({"last_page":true,"file_list":[{"fid":"b"}]}),
    );
    let stop = AtomicBool::new(false);
    let rows = client(vec![first.clone(), second])
        .list("0", &stop, end())
        .unwrap();
    assert_eq!(rows[1]["fid"], "b");
    assert_eq!(
        client(vec![first.clone(), first]).list("0", &stop, end()),
        Err(Failure::Invalid)
    );
}
#[test]
fn native_folder_move_and_rename_use_cloud_ids() {
    let c = client(vec![
        (
            "/open/v1/dir",
            json!({"pdir_fid":"0","dir_path":"folder"}),
            json!({"fid":"d"}),
        ),
        (
            "/open/v1/file/move",
            json!({"to_pdir_fid":"d","fid_list":["item"]}),
            json!({"finish":1}),
        ),
        (
            "/open/v1/file/rename/batch",
            json!({"rename_list":[{"fid":"item","file_name":"new","origin_file_name":"old"}]}),
            json!({}),
        ),
    ]);
    assert_eq!(c.folder("0", "folder").unwrap(), "d");
    c.relocate("item", "d", &AtomicBool::new(false), end())
        .unwrap();
    c.rename("item", "old", "new").unwrap();
}
#[test]
fn upload_and_download_without_node_or_external_network() {
    let mut steps = vec![(
        "/open/v1/file/upload_pre",
        json!({"size":3,"file_name":"a.txt"}),
        json!({"finish":0,"task_id":"task","part_size":2}),
    )];
    for (number, part) in [(1, "ab"), (2, "c")] {
        steps.push(("/open/v1/file/get_upload_urls",json!({"task_id":"task","part_info_list":[{"part_number":number,"part_size":part.len()}]}),
            json!({"upload_urls":[{"part_number":number,"upload_url":"https://bucket.aliyuncs.com/put","signature_info":{"signature":"part"}}]})));
        steps.push(("/put", json!(part), Value::Null));
    }
    steps.push((
        "/open/v1/file/upload_finish",
        json!({"part_info_list":[{"part_number":1,"etag":"ok"},{"part_number":2,"etag":"ok"}]}),
        json!({"finish":1,"fid":"a"}),
    ));
    steps.push((
        "/open/v1/file/get_download_url",
        json!({"fid":"a"}),
        json!({"fid":"a","file_name":"a.txt","size":3,"download_url":"https://cdn.quark.cn/get"}),
    ));
    steps.push(("/get", Value::Null, Value::Null));
    let client = client(steps);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, b"abc").unwrap();
    let stop = AtomicBool::new(false);
    assert_eq!(client.upload("0", &path, &stop, end()).unwrap(), "a");
    let output = dir.path().join("download");
    client
        .download(
            "a",
            "a.txt",
            3,
            &mut File::create_new(&output).unwrap(),
            &stop,
            end(),
        )
        .unwrap();
    assert_eq!(std::fs::read(output).unwrap(), b"abc");
}
