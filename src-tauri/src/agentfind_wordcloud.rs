//! Local conversation word cloud over AgentFind's read-only FTS index.
//!
//! No network, no Python. The query is bounded by rows/chars/time so a large
//! Qoder/WorkBuddy archive cannot block the UI.

use rusqlite::{params_from_iter, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_ROWS: usize = 40_000;
const PREBUILD_BUDGET: Duration = Duration::from_secs(4);
const SHARD_ROWS: usize = 2_000;
const MAX_CHARS: usize = 8_000_000;
const MAX_ITEMS: usize = 60;
const MAX_SECONDS: u64 = 3;

#[derive(Default, Serialize, Deserialize)]
struct CacheEntry {
    sig: String,
    rows: Vec<CacheRow>,
    #[serde(default)]
    built_days: Vec<String>,
    #[serde(default)]
    complete: bool,
    #[serde(default)]
    day_progress: HashMap<String, i64>,
}

#[derive(Default, Serialize, Deserialize)]
struct CacheRow {
    role: String,
    day: String,
    source: String,
    project: String,
    project_name: String,
    messages: u64,
    chars: u64,
    terms: HashMap<String, u64>,
}

#[derive(Default)]
struct BuildRow {
    role: String,
    day: String,
    source: String,
    project: String,
    project_name: String,
    messages: u64,
    chars: u64,
    terms: HashMap<String, u64>,
}

#[derive(Default)]
pub struct Query {
    pub role: String,
    pub sources: Vec<String>,
    pub from: String,
    pub to: String,
    pub project: String,
    pub q: String,
    pub term: String,
    pub mode: String,
}

const ZH_WORDS: &[&str] = &[
    "继续", "暂停", "取消", "返回", "查看", "找到", "查找", "搜索", "下载", "上传", "分享", "翻译",
    "总结", "摘要", "分析", "对比", "比较", "解释", "示例", "建议", "需求", "方案", "问题", "原因",
    "结果", "内容", "用户", "正文", "界面", "词云", "主题", "短句", "关键词", "统计", "计数", "日期",
    "时间", "会话", "对话", "消息", "角色", "数据", "分词", "中文", "英文", "技术", "代码", "项目",
    "文件", "目录", "路径", "日志", "文档", "报告", "文本", "表格", "图片", "视频", "文章", "论文",
    "大纲", "计划", "任务", "作业", "学习", "研究", "实验", "科研", "教程", "知识", "问答", "原理",
    "算法", "模型", "样本", "数据库", "接口", "前端", "后端", "服务端", "客户端", "网页", "页面",
    "浏览器", "脚本", "程序", "应用", "工具", "组件", "按钮", "样式", "布局", "控制台", "终端",
    "命令", "提示", "代理", "智能体", "自动化", "编程", "语言", "环境", "依赖", "软件", "插件",
    "技能", "配置", "环境变量", "权限", "登录", "账号", "令牌", "网络", "请求", "响应", "缓存",
    "索引", "存储", "字段", "参数", "记录", "筛选", "过滤", "排序", "导入", "导出", "功能", "开发",
    "实现", "新增", "添加", "创建", "删除", "修改", "更新", "重构", "改进", "优化", "调整", "支持",
    "保留", "显示", "隐藏", "清理", "保存", "完成", "处理", "检测", "检查", "验证", "运行", "执行",
    "测试", "回归", "编译", "构建", "安装", "部署", "发布", "上线", "集成", "本地", "远程", "服务器",
    "修复", "调试", "排查", "报错", "错误", "异常", "故障", "崩溃", "失败", "卡顿", "性能", "延迟",
    "内存", "超时", "并发", "线程", "进程", "只读", "重复", "可视化", "绘图", "图表", "指标", "趋势",
    "平均值", "汇总", "采集", "对账", "转换", "类型", "数量", "日历", "会议", "邮件", "日程", "整理",
    "待办", "出行", "天气", "旅行", "行程", "推荐", "清单", "商品", "订单", "预算", "账单", "价格",
    "费用", "阅读", "写作", "撰写", "起草", "润色", "改写", "编辑", "说明", "操作", "步骤", "指南",
    "安全", "风险", "凭据", "密钥", "脱敏", "规则", "版本", "流程", "工程", "安装包", "测试用例",
    "词频", "口癖", "常用语", "表达", "习惯", "提问", "回答", "短语", "排行", "看板", "自定义",
    "今天", "昨天", "本月", "今年", "人工智能", "机器学习", "深度学习", "神经网络", "大语言模型",
    "扩散模型", "预测", "训练", "推理", "损失函数", "优化器", "超参数", "锂电池", "电池", "充电",
    "放电", "储能", "新能源", "控制", "自动控制", "数字孪生", "剩余寿命", "退化", "寿命", "传感器",
    "信号", "特征", "数据集", "评估", "基线", "误差", "准确率", "泛化", "过拟合", "归一化", "标准化",
    "回归", "分类", "聚类", "时间序列", "相关性", "概率", "随机", "申请", "面试", "简历", "经历",
    "竞赛", "成绩", "专业", "排版", "格式", "字体", "配色", "滚动", "弹窗", "下拉", "分组", "密码",
    "备份", "恢复", "回滚", "同步", "兼容", "开源", "仓库", "提交", "分支", "合并",
];

const EN_STOP: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "have", "were", "was", "are", "you",
    "your", "但是", "then", "than", "there", "这里", "there", "will", "would", "could", "should",
    "can", "into", "about", "after", "before", "when", "where", "which", "what", "why", "how",
    "please", "just", "more", "some", "any", "all", "also", "现在", "then", "them", "they",
];

fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("<system") || t.starts_with("<user") {
            continue;
        }
        if !out.is_empty() { out.push(' '); }
        out.push_str(t);
    }
    out
}

fn is_han(c: char) -> bool {
    ('\u{3400}'..='\u{4dbf}').contains(&c)
        || ('\u{4e00}'..='\u{9fff}').contains(&c)
        || ('\u{f900}'..='\u{faff}').contains(&c)
}

fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '#' | '-') {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric()
                || matches!(chars[i], '_' | '.' | '+' | '#' | '-')) { i += 1; }
            let word: String = chars[start..i].iter().collect::<String>().to_lowercase();
            let word = word.trim_matches(['.', '-', '_']).to_string();
            if word.len() >= 3 && !EN_STOP.contains(&word.as_str()) {
                out.push(word);
            }
            continue;
        }
        if is_han(c) {
            let mut best = "";
            for w in ZH_WORDS {
                let wc: Vec<char> = w.chars().collect();
                if !wc.is_empty() && i + wc.len() <= chars.len()
                    && chars[i..i + wc.len()] == wc[..] && wc.len() > best.chars().count() {
                    best = w;
                }
            }
            if best.is_empty() {
                i += 1;
            } else {
                out.push(best.to_string());
                i += best.chars().count();
            }
            continue;
        }
        i += 1;
    }
    out
}

fn cache_file(db: &Path) -> PathBuf {
    db.with_file_name("wordcloud-cache.json")
}

fn load_cache(db: &Path) -> HashMap<String, CacheEntry> {
    std::fs::read_to_string(cache_file(db)).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_cache(db: &Path, cache: &HashMap<String, CacheEntry>) {
    let path = cache_file(db);
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if let Ok(text) = serde_json::to_string(cache) {
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Build one (file, day) shard. The caller controls how many shards run per pass.
fn build_day(con: &Connection, path: &str, day: &str, cursor: i64, deadline: Instant)
    -> Result<(Vec<CacheRow>, i64, bool), String> {
    let mut rows: HashMap<(String, String, String, String), BuildRow> = HashMap::new();
    let mut stmt = con.prepare(
        "select m.rowid,m.body,m.role,s.source,s.project,s.project_name \
         from msg_fts m join session s on s.sid=m.sid \
         where s.src_file=?1 and coalesce(m.day,'')=?2 and m.rowid>?3 \
         order by m.rowid limit ?4"
    ).map_err(|e| e.to_string())?;
    let mapped = stmt.query_map(rusqlite::params![path, day, cursor, (SHARD_ROWS + 1) as i64], |r| Ok((
        r.get::<_, i64>(0).unwrap_or(cursor),
        r.get::<_, String>(1).unwrap_or_default(),
        r.get::<_, String>(2).unwrap_or_default(),
        r.get::<_, String>(3).unwrap_or_default(),
        r.get::<_, String>(4).unwrap_or_default(),
        r.get::<_, String>(5).unwrap_or_default(),
    ))).map_err(|e| e.to_string())?;
    let mut last = cursor;
    let mut rows_seen = 0usize;
    let mut finished = true;
    for row in mapped {
        if rows_seen >= SHARD_ROWS || Instant::now() >= deadline {
            finished = false;
            break;
        }
        let (rid, body, role, source, project, project_name) = row.map_err(|e| e.to_string())?;
        last = rid;
        rows_seen += 1;
        let key = (role.clone(), source.clone(), project.clone(), project_name.clone());
        let br = rows.entry(key).or_insert_with(|| BuildRow {
            role, day: day.to_string(), source, project, project_name, ..Default::default()
        });
        br.messages += 1;
        br.chars += body.chars().count() as u64;
        let mut seen = HashSet::new();
        for term in tokens(&clean(&body)) {
            if seen.insert(term.clone()) { *br.terms.entry(term).or_insert(0) += 1; }
        }
    }
    Ok((rows.into_values().map(|r| CacheRow {
        role: r.role, day: r.day, source: r.source, project: r.project, project_name: r.project_name,
        messages: r.messages, chars: r.chars, terms: r.terms,
    }).collect(), last, finished))
}

/// Background builder: at most `max_files` files and `max_days` day shards per pass.
/// Returns the number of shards built. Incomplete entries stay `complete=false`.
pub fn prebuild(con: &Connection, db: &Path, max_files: usize, max_days: usize) -> Result<usize, String> {
    prebuild_with_budget(con, db, max_files, max_days, PREBUILD_BUDGET)
}

fn prebuild_with_budget(con: &Connection, db: &Path, max_files: usize, max_days: usize, budget: Duration) -> Result<usize, String> {
    let started = Instant::now();
    let mut current: Vec<(String, String)> = Vec::new();
    let mut stmt = con.prepare("select path,sig from file").map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    for row in rows { current.push(row.map_err(|e| e.to_string())?); }
    let mut cache = load_cache(db);
    let mut built = 0usize;
    let mut files_seen = 0usize;
    let mut changed = false;
    for (path, sig) in &current {
        if files_seen >= max_files || started.elapsed() >= budget { break; }
        let entry = cache.entry(path.clone()).or_default();
        if entry.sig != *sig {
            *entry = CacheEntry { sig: sig.clone(), ..Default::default() };
            changed = true;
        }
        if entry.complete { continue; }
        files_seen += 1;
        let mut day_stmt = con.prepare(
            "select distinct coalesce(m.day,'') from msg_fts m join session s on s.sid=m.sid where s.src_file=?1"
        ).map_err(|e| e.to_string())?;
        let days: Vec<String> = day_stmt.query_map([path], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?.flatten().collect();
        if days.is_empty() {
            entry.complete = true; changed = true; continue;
        }
        let missing: Vec<String> = days.iter().filter(|d| !entry.built_days.contains(d)).cloned().collect();
        for day in missing {
            loop {
                if built >= max_days || started.elapsed() >= budget { break; }
                let cursor = entry.day_progress.get(&day).copied().unwrap_or(0);
                if cursor == 0 { entry.rows.retain(|r| r.day != day); }
                let (rows, last, finished) = build_day(con, path, &day, cursor, started + budget)?;
                entry.rows.extend(rows);
                if finished {
                    entry.built_days.push(day.clone());
                    entry.day_progress.remove(&day);
                } else {
                    entry.day_progress.insert(day.clone(), last);
                }
                built += 1; changed = true;
                if finished || started.elapsed() >= budget { break; }
            }
            if built >= max_days || started.elapsed() >= budget { break; }
        }
        entry.complete = days.iter().all(|d| entry.built_days.contains(d));
        if built >= max_days { break; }
    }
    if changed { save_cache(db, &cache); }
    Ok(built)
}

/// Read-only aggregate over the on-disk cache. The HTTP layer must never
/// build cache synchronously; AgentFind's background scan does that.
pub fn query_cached(con: &Connection, db: &Path, q: &Query) -> Result<Value, String> {
    let mut current: Vec<(String, String)> = Vec::new();
    let mut stmt = con.prepare("select path,sig from file").map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    for row in rows { current.push(row.map_err(|e| e.to_string())?); }
    let cache = load_cache(db);
    let role = if q.role.is_empty() { "user" } else { q.role.as_str() };
    let sources: HashSet<&str> = q.sources.iter().map(String::as_str).collect();
    let mut building = false;
    let mut counts: HashMap<String, (u64, HashSet<String>)> = HashMap::new();
    let mut sessions: HashSet<String> = HashSet::new();
    let (mut messages, mut chars, mut unknown_time) = (0u64, 0u64, 0u64);
    for (path, sig) in &current {
        let Some(entry) = cache.get(path).filter(|e| e.sig == *sig) else { building = true; continue };
        building |= !entry.complete;
        for row in &entry.rows {
            if role != "both" && row.role != role { continue; }
            if !sources.is_empty() && !sources.contains(row.source.as_str()) { continue; }
            if !q.from.is_empty() && row.day.as_str() < q.from.as_str() { continue; }
            if !q.to.is_empty() && row.day.as_str() > q.to.as_str() { continue; }
            if !q.project.is_empty() && row.project != q.project && row.project_name != q.project { continue; }
            messages += row.messages; chars += row.chars;
            if row.day.is_empty() { unknown_time += row.messages; }
            sessions.insert(path.clone());
            for (term, n) in &row.terms {
                let e = counts.entry(term.clone()).or_default();
                e.0 += *n; e.1.insert(path.clone());
            }
        }
    }
    let mut items: Vec<Value> = counts.into_iter().map(|(text, (count, ss))| json!({
        "text": text, "count": count, "messages": count, "sessions": ss.len()
    })).collect();
    items.sort_by(|a, b| b["count"].as_u64().cmp(&a["count"].as_u64()));
    items.truncate(MAX_ITEMS);
    let mut out = json!({
        "summary": {"messages": messages, "sessions": sessions.len(), "characters": chars,
            "unknown_time": unknown_time, "truncated": false, "building": building,
            "truncation_reasons": []},
        "items": items, "matches": [],
        "notes": [if building { "词云缓存正在后台建立；当前显示已完成的日分片。" } else { "词频来自按文件签名落盘的增量缓存。" }],
        "mode": if q.mode.is_empty() { "words" } else { &q.mode },
    });
    Ok(out)
}

fn snippet(body: &str, term: &str) -> String {
    let low = body.to_lowercase();
    if let Some(pos) = low.find(&term.to_lowercase()) {
        let chars: Vec<char> = body.chars().collect();
        let byte_pos = body[..pos].chars().count();
        let start = byte_pos.saturating_sub(50);
        let end = (byte_pos + term.chars().count() + 110).min(chars.len());
        let mut s: String = chars[start..end].iter().collect();
        if start > 0 { s.insert_str(0, "…"); }
        if end < chars.len() { s.push('…'); }
        return s.replace('\n', " ");
    }
    body.chars().take(180).collect()
}

pub fn query(con: &Connection, q: &Query) -> Result<Value, String> {
    let mut sql = String::from(
        "select m.body,m.sid,m.role,m.ts,m.day,m.seq,s.source,s.label,s.title,s.project,s.project_name \
         from msg_fts m join session s on s.sid=m.sid where 1=1");
    let mut binds: Vec<String> = Vec::new();
    let role = if q.role.is_empty() { "user" } else { &q.role };
    if role != "both" {
        sql.push_str(" and m.role=?"); binds.push(role.to_string());
    }
    if !q.sources.is_empty() {
        sql.push_str(" and s.source in (");
        for i in 0..q.sources.len() {
            if i > 0 { sql.push(','); }
            sql.push('?');
            binds.push(q.sources[i].clone());
        }
        sql.push(')');
    }
    if !q.from.is_empty() { sql.push_str(" and m.day>=?"); binds.push(q.from.clone()); }
    if !q.to.is_empty() { sql.push_str(" and m.day<=?"); binds.push(q.to.clone()); }
    if !q.project.is_empty() {
        sql.push_str(" and (s.project=? or s.project_name=?)");
        binds.push(q.project.clone()); binds.push(q.project.clone());
    }
    if !q.q.is_empty() {
        sql.push_str(" and m.body like ?");
        binds.push(format!("%{}%", q.q));
    }
    sql.push_str(" order by m.rowid desc limit 40000");

    let started = Instant::now();
    let mut stmt = con.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt.query_map(params_from_iter(binds.iter()), |r| Ok((
        r.get::<_, String>(0).unwrap_or_default(),
        r.get::<_, String>(1).unwrap_or_default(),
        r.get::<_, String>(2).unwrap_or_default(),
        r.get::<_, Option<f64>>(3).unwrap_or(None),
        r.get::<_, Option<String>>(4).unwrap_or(None),
        r.get::<_, i64>(5).unwrap_or(0),
        r.get::<_, String>(6).unwrap_or_default(),
        r.get::<_, String>(7).unwrap_or_default(),
        r.get::<_, String>(8).unwrap_or_default(),
        r.get::<_, String>(9).unwrap_or_default(),
        r.get::<_, String>(10).unwrap_or_default(),
    ))).map_err(|e| e.to_string())?;

    let mut counts: HashMap<String, (u64, u64, HashSet<String>)> = HashMap::new();
    let mut sessions: HashSet<String> = HashSet::new();
    let mut messages = 0i64;
    let mut chars = 0usize;
    let mut unknown_time = 0i64;
    let mut matches: Vec<Value> = Vec::new();
    let mut truncated = false;

    for row in rows {
        if messages as usize >= MAX_ROWS || chars >= MAX_CHARS
            || started.elapsed().as_secs() >= MAX_SECONDS {
            truncated = true;
            break;
        }
        let (body, sid, row_role, ts, day, seq, source, label, title, project, project_name) = row.map_err(|e| e.to_string())?;
        messages += 1;
        chars += body.chars().count();
        sessions.insert(sid.clone());
        if day.as_deref().unwrap_or("").is_empty() { unknown_time += 1; }
        if !q.term.is_empty() && body.to_lowercase().contains(&q.term.to_lowercase()) {
            if matches.len() < 20 {
                matches.push(json!({
                    "sid": sid, "seq": seq, "role": row_role, "ts": ts, "day": day,
                    "source": source, "label": label, "title": title, "project": project,
                    "project_name": project_name, "text": snippet(&body, &q.term),
                }));
            }
        }
        let clean = clean(&body);
        let mut seen = HashSet::new();
        for term in tokens(&clean) {
            if !seen.insert(term.clone()) { continue; }
            let e = counts.entry(term).or_insert_with(|| (0, 0, HashSet::new()));
            e.0 += 1; e.1 += 1; e.2.insert(sid.clone());
        }
    }

    let mut items: Vec<Value> = counts.into_iter().map(|(text, (count, msgs, ss))| json!({
        "text": text, "count": count, "messages": msgs, "sessions": ss.len()
    })).collect();
    items.sort_by(|a, b| b["count"].as_u64().cmp(&a["count"].as_u64()));
    items.truncate(MAX_ITEMS);
    Ok(json!({
        "summary": {
            "messages": messages, "sessions": sessions.len(), "characters": chars,
            "unknown_time": unknown_time, "truncated": truncated,
            "truncation_reasons": if truncated { vec!["limit"] } else { Vec::<&str>::new() },
        },
        "items": items, "matches": matches,
        "notes": ["词云只在 AgentFind 本地索引上统计，不上传对话；中文使用内置轻量词典，英文按词边界统计。"],
        "mode": if q.mode.is_empty() { "words" } else { &q.mode },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentfind_index::ensure_schema;

    #[test]
    fn cached_wordcloud_does_not_truncate_large_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let con = Connection::open(&db).unwrap();
        ensure_schema(&con).unwrap();
        con.execute("insert into file(path,sig,source) values('f','sig-1','codex')", []).unwrap();
        con.execute("insert into session(sid,source,label,title,project,project_name,started,ended,day,n_msg,models,branch,src_file,artifacts,auto) values('s1','codex','Codex','t','p','p',1,2,'2026-12-01',1,'','','f','',0)", []).unwrap();
        con.execute_batch("begin").unwrap();
        for seq in 1..=40_001i64 {
            con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values(?1,'s1','user',1,'2026-12-01',?2)",
                rusqlite::params!["测试", seq]).unwrap();
        }
        con.execute_batch("commit").unwrap();
        let q = Query { role: "user".into(), ..Default::default() };
        assert!(prebuild_with_budget(&con, &db, 1, 100, Duration::from_secs(60)).unwrap() >= 20);
        let first = query_cached(&con, &db, &q).unwrap();
        assert_eq!(first["summary"]["messages"].as_i64(), Some(40_001));
        assert_eq!(first["summary"]["truncated"], false);
        assert!(db.with_file_name("wordcloud-cache.json").is_file());
        con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values(?1,'s1','user',1,'2026-12-01',40002)", ["测试"]).unwrap();
        let hit = query_cached(&con, &db, &q).unwrap();
        assert_eq!(hit["summary"]["messages"].as_i64(), Some(40_001), "unchanged file signature must reuse disk cache");
    }

    #[test]
    fn prebuild_respects_time_budget() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let con = Connection::open(&db).unwrap();
        ensure_schema(&con).unwrap();
        con.execute("insert into file(path,sig,source) values('f','sig-1','codex')", []).unwrap();
        con.execute("insert into session(sid,source,label,title,project,project_name,started,ended,day,n_msg,models,branch,src_file,artifacts,auto) values('s1','codex','Codex','t','p','p',1,2,'2026-12-01',1,'','','f','',0)", []).unwrap();
        con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values('预算测试','s1','user',1,'2026-12-01',1)", []).unwrap();
        assert_eq!(prebuild_with_budget(&con, &db, 1, 1, Duration::ZERO).unwrap(), 0);
        let building = query_cached(&con, &db, &Query { role: "user".into(), ..Default::default() }).unwrap();
        assert_eq!(building["summary"]["building"], true);
        assert_eq!(prebuild(&con, &db, 1, 1).unwrap(), 1);
        let done = query_cached(&con, &db, &Query { role: "user".into(), ..Default::default() }).unwrap();
        assert_eq!(done["summary"]["building"], false);
    }

    #[test]
    fn prebuild_respects_day_shard_limit_and_reports_building() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("index.sqlite");
        let con = Connection::open(&db).unwrap();
        ensure_schema(&con).unwrap();
        con.execute("insert into file(path,sig,source) values('f','sig-1','codex')", []).unwrap();
        con.execute("insert into session(sid,source,label,title,project,project_name,started,ended,day,n_msg,models,branch,src_file,artifacts,auto) values('s1','codex','Codex','t','p','p',1,2,'2026-12-01',1,'','','f','',0)", []).unwrap();
        con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values('测试一','s1','user',1,'2026-12-01',1)", []).unwrap();
        con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values('测试二','s1','user',1,'2026-12-02',2)", []).unwrap();
        let q = Query { role: "user".into(), ..Default::default() };
        assert_eq!(prebuild(&con, &db, 1, 1).unwrap(), 1, "one day shard per pass");
        let partial = query_cached(&con, &db, &q).unwrap();
        assert_eq!(partial["summary"]["building"], true);
        assert_eq!(partial["summary"]["messages"].as_i64(), Some(1));
        assert_eq!(prebuild(&con, &db, 1, 1).unwrap(), 1);
        let complete = query_cached(&con, &db, &q).unwrap();
        assert_eq!(complete["summary"]["building"], false);
        assert_eq!(complete["summary"]["messages"].as_i64(), Some(2));
    }

    #[test]
    fn wordcloud_counts_local_terms_and_matches() {
        let con = Connection::open_in_memory().unwrap();
        ensure_schema(&con).unwrap();
        con.execute("insert into session(sid,source,label,title,project,project_name,started,ended,day,n_msg,models,branch,src_file,artifacts,auto) values('s1','codex','Codex','t','p','p',1,2,'2026-12-01',1,'','','f','',0)", []).unwrap();
        con.execute("insert into msg_fts(body,sid,role,ts,day,seq) values(?1,'s1','user',1,'2026-12-01',1)", ["请检查部署失败并修复测试"]).unwrap();
        let out = query(&con, &Query { role: "user".into(), ..Default::default() }).unwrap();
        let items = out["items"].as_array().unwrap();
        assert!(items.iter().any(|i| i["text"] == "部署"));
        assert!(items.iter().any(|i| i["text"] == "测试"));
        assert!(out["summary"]["messages"].as_i64().unwrap() >= 1);
        let out2 = query(&con, &Query { role: "user".into(), term: "部署".into(), ..Default::default() }).unwrap();
        assert_eq!(out2["matches"].as_array().unwrap().len(), 1);
    }
}
