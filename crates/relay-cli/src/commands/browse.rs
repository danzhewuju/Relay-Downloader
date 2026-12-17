//! Shared list display, cursor navigation and interactive actions.

use super::*;
use relay_protocol::{FileListItem, JobListResponse};

const PAGE_SIZE: u32 = 15;

#[derive(Default)]
pub(super) struct PageHistory {
    cursors: Vec<String>,
}

impl PageHistory {
    pub(super) fn cursor(&self) -> Option<&str> {
        self.cursors.last().map(String::as_str)
    }

    pub(super) fn advance(&mut self, next: Option<String>) -> Result<bool> {
        let Some(next) = next else { return Ok(false) };
        if next.is_empty() || self.cursors.contains(&next) {
            bail!("服务器返回了无效或重复的分页游标，请从首页重试。");
        }
        self.cursors.push(next);
        Ok(true)
    }

    fn number(&self) -> usize {
        self.cursors.len() + 1
    }

    fn back(&mut self) -> bool {
        self.cursors.pop().is_some()
    }
}

pub(super) async fn fetch_job_page(
    api: &ApiClient,
    cursor: Option<&str>,
    limit: u32,
) -> Result<JobListResponse> {
    match api.list_jobs(cursor, limit).await {
        Ok(page) => Ok(page),
        Err(error)
            if matches!(
                error.status,
                Some(StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED)
            ) =>
        {
            bail!("当前服务器不支持任务列表，请升级服务端。已知任务 ID 时仍可运行 relay status <任务 ID>。")
        }
        Err(error) => Err(error).context("无法加载任务列表"),
    }
}

fn job_name(job: &JobListItem) -> String {
    let name = job.first_path.as_deref().unwrap_or("（无文件）");
    if job.file_count > 1 {
        format!("[{} 个] {name}", job.file_count)
    } else {
        name.to_owned()
    }
}

pub(super) fn print_job_page(jobs: &[JobListItem], numbered: bool) {
    let rows = jobs
        .iter()
        .map(|job| {
            vec![
                job.job_id.clone(),
                job_name(job),
                job_state_label(job.status).to_owned(),
                format_job_bytes(job.bytes_done, job.bytes_total),
            ]
        })
        .collect();
    ui::print_listing(
        &["任务 ID", "文件", "状态", "服务端取件进度"],
        rows,
        1,
        numbered,
    );
}

pub(super) fn print_file_page(files: &[FileListItem], numbered: bool) {
    let rows = files
        .iter()
        .map(|file| {
            vec![
                file.file_id.clone(),
                file.job_id.clone(),
                file.path.clone(),
                format_size(file.size),
                file.cached_at.format("%Y-%m-%d %H:%M").to_string(),
            ]
        })
        .collect();
    ui::print_listing(
        &["文件 ID", "任务 ID", "相对路径", "大小", "缓存时间 (UTC)"],
        rows,
        2,
        numbered,
    );
}

#[derive(Debug, PartialEq, Eq)]
enum Choice {
    Back,
    Reload,
    Search,
    Details(usize),
    Download(usize),
    Delete(usize),
    Control(JobControl, usize),
}

fn control_key(key: &str) -> Option<JobControl> {
    match key {
        "p" | "P" => Some(JobControl::Pause),
        "r" | "R" => Some(JobControl::Resume),
        "c" | "C" => Some(JobControl::Cancel),
        _ => None,
    }
}

fn row_choice(input: &str, count: usize) -> Option<Choice> {
    let input = input.trim();
    let (key, number) = if input.as_bytes().first()?.is_ascii_alphabetic() {
        input.split_at(1)
    } else {
        ("", input)
    };
    let index = number.trim().parse::<usize>().ok()?.checked_sub(1)?;
    if index >= count {
        return None;
    }
    Some(match key {
        "" => Choice::Details(index),
        "d" | "D" => Choice::Delete(index),
        "g" | "G" => Choice::Download(index),
        _ => Choice::Control(control_key(key)?, index),
    })
}

enum List<'a> {
    Files(&'a [FileListItem]),
    Jobs(&'a [JobListItem]),
}

fn choose(list: List<'_>, pages: &mut PageHistory, next: Option<String>) -> Result<Choice> {
    let (count, download, delete) = match list {
        List::Files(files) => (files.len(), !files.is_empty(), !files.is_empty()),
        List::Jobs(jobs) => (
            jobs.len(),
            jobs.iter()
                .any(|j| matches!(j.status, JobState::Ready | JobState::Partial)),
            jobs.iter().any(|j| j.status.can_remove()),
        ),
    };
    let files = matches!(list, List::Files(_));
    let mut actions = Vec::new();
    if count > 0 {
        actions.push("序号 查看详情");
    }
    if download {
        actions.push("g 序号 下载");
    }
    if let List::Jobs(jobs) = list {
        for (action, hint) in [
            (JobControl::Pause, "p 序号 暂停"),
            (JobControl::Resume, "r 序号 继续"),
            (JobControl::Cancel, "c 序号 取消"),
        ] {
            if jobs.iter().any(|job| action.allowed(job.status)) {
                actions.push(hint);
            }
        }
    }
    if delete {
        actions.push(if files {
            "d 序号 删除远端文件"
        } else {
            "d 序号 删除任务记录"
        });
    }
    if files {
        actions.push("s 筛选");
    }
    let mut nav = Vec::new();
    if pages.number() > 1 {
        nav.extend(["p 上一页", "h 首页"]);
    }
    if next.is_some() {
        nav.push("n 下一页");
    }
    nav.extend(["r 刷新本页", "0 返回主菜单"]);
    println!("{}", actions.join("  /  "));
    let prompt = nav.join("  /  ");
    loop {
        let input = ui::read_line(&prompt, Some("0"))?;
        match input.to_ascii_lowercase().as_str() {
            "0" | "q" => return Ok(Choice::Back),
            "s" if files => return Ok(Choice::Search),
            "r" => return Ok(Choice::Reload),
            "h" => pages.cursors.clear(),
            "p" if pages.back() => (),
            "n" if next.is_some() => {
                pages.advance(next)?;
            }
            _ => {
                if let Some(choice) = row_choice(&input, count)
                    .filter(|choice| !files || !matches!(choice, Choice::Control(..)))
                {
                    return Ok(choice);
                }
                println!("请输入本页序号或上方列出的操作。");
                continue;
            }
        }
        return Ok(Choice::Reload);
    }
}

pub(super) async fn menu_browse(session: &Session) -> Result<()> {
    let mut pages = PageHistory::default();
    let mut query = None;
    loop {
        let page = session
            .api
            .list_files(pages.cursor(), PAGE_SIZE, query.as_deref())
            .await
            .context("无法加载远端文件")?;
        if page.files.is_empty() && pages.back() {
            continue;
        }
        println!(
            "\n远端文件 · 第 {} 页 · {}",
            pages.number(),
            query.as_deref().unwrap_or("全部文件")
        );
        if page.files.is_empty() {
            if query.is_some() {
                println!("没有匹配的文件。选择 s 重新筛选，留空可显示全部。");
            } else {
                println!("暂无可下载的文件。可在主菜单选择「3 查看任务」检查取件进度。");
                return Ok(());
            }
        } else {
            print_file_page(&page.files, true);
        }
        let choice = choose(List::Files(&page.files), &mut pages, page.next_cursor)?;
        let result = match choice {
            Choice::Back => return Ok(()),
            Choice::Reload | Choice::Control(..) => continue,
            Choice::Search => {
                let text = ui::read_line("文件名或路径关键词（留空显示全部，0 取消）", None)?;
                if text != "0" {
                    query = (!text.is_empty()).then_some(text);
                    pages = PageHistory::default();
                }
                continue;
            }
            Choice::Details(i) => file_details(session, &page.files[i]).await,
            Choice::Download(i) => {
                menu_download(session, &page.files[i].file_id, &page.files[i].path).await
            }
            Choice::Delete(i) => {
                remove_files(session, std::slice::from_ref(&page.files[i].file_id), false)
                    .await
                    .map(|_| ())
            }
        };
        if let Err(error) = result {
            eprintln!("错误：{error:#}");
        }
    }
}

async fn file_details(session: &Session, file: &FileListItem) -> Result<()> {
    println!(
        "\n{} · {} · {}\n{}",
        file.file_id,
        file.job_id,
        format_size(file.size),
        file.path
    );
    loop {
        match ui::read_line("1) 下载  2) 删除远端文件  0) 返回", Some("0"))?
            .to_ascii_lowercase()
            .as_str()
        {
            "1" | "g" => return menu_download(session, &file.file_id, &file.path).await,
            "2" | "d" => {
                return remove_files(session, std::slice::from_ref(&file.file_id), false)
                    .await
                    .map(|_| ())
            }
            "0" | "q" => return Ok(()),
            _ => println!("请输入 1、2 或 0。"),
        }
    }
}

pub(super) async fn menu_view_job(session: &Session) -> Result<()> {
    let mut pages = PageHistory::default();
    loop {
        let page = fetch_job_page(&session.api, pages.cursor(), PAGE_SIZE).await?;
        if page.jobs.is_empty() {
            if pages.back() {
                continue;
            }
            println!("当前账号暂无任务。可在主菜单选择「1 新建下载」。");
            return Ok(());
        }
        println!("\n任务列表 · 第 {} 页（最新在前）", pages.number());
        print_job_page(&page.jobs, true);
        let choice = choose(List::Jobs(&page.jobs), &mut pages, page.next_cursor)?;
        let result = match choice {
            Choice::Back => return Ok(()),
            Choice::Reload | Choice::Search => continue,
            Choice::Details(i) => job_details(session, &page.jobs[i].job_id).await,
            Choice::Delete(i) => remove_job_record(session, &page.jobs[i].job_id, false).await,
            Choice::Control(action, i) => {
                let job = &page.jobs[i];
                if !action.allowed(job.status) {
                    println!(
                        "任务 {} 当前{}，无法{}。",
                        job.job_id,
                        job_state_label(job.status),
                        action.label()
                    );
                    continue;
                }
                control_job(session, &job.job_id, action, false).await
            }
            Choice::Download(i) => {
                let job = &page.jobs[i];
                if matches!(job.status, JobState::Ready | JobState::Partial) {
                    menu_download(session, &job.job_id, &job_name(job)).await
                } else {
                    println!(
                        "任务 {} 当前{}，请输入序号查看详情。",
                        job.job_id,
                        job_state_label(job.status)
                    );
                    continue;
                }
            }
        };
        if let Err(error) = result {
            eprintln!("错误：{error:#}");
        }
    }
}

async fn menu_download(session: &Session, id: &str, name: &str) -> Result<()> {
    let dir = config::absolute_download_dir(&session.config, None)?;
    println!("\n下载到本机 · {id} · {name}");
    let chosen = ui::read_line(
        "本次保存目录（回车使用默认目录，0 取消）",
        Some(&dir.to_string_lossy()),
    )?;
    if chosen == "0" {
        return Ok(());
    }
    let chosen = unquote(&chosen);
    if chosen.trim().is_empty() {
        bail!("保存目录不能为空。");
    }
    let options = session.download_options(Some(Path::new(chosen)), None, false, false)?;
    let summary = if parse_job_id(id).is_some() {
        download_job(&session.api, id, &options).await?
    } else {
        download_single_file(&session.api, id, &options).await?
    };
    finish_downloads(&summary)?;
    Ok(())
}

pub(super) async fn menu_new_download(session: &Session) -> Result<()> {
    let source = ui::read_line("输入文件直链或本地 JSON 清单路径（0 返回）", Some("0"))?;
    if source == "0" {
        return Ok(());
    }
    let source = unquote(&source);
    let manifest = if source.contains("://") {
        let url = Url::parse(source).context("文件直链格式无效")?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("文件直链仅支持 http 和 https。也可输入本地 JSON 清单路径。");
        }
        match build_url_manifest(source, None) {
            Ok(manifest) => manifest,
            Err(_) => {
                let name = ui::read_line(
                    "无法推断有效文件名，请输入保存用的相对路径（0 返回）",
                    Some("0"),
                )?;
                if name == "0" {
                    return Ok(());
                }
                build_url_manifest(source, Some(&name))?
            }
        }
    } else {
        build_manifest(source, true)?
    };
    println!(
        "共 {} 个文件，首个文件为 {}。",
        manifest.files.len(),
        manifest.files[0].path
    );
    let created = submit_with_retry(&session.api, &manifest, &random_key()).await?;
    println!(
        "任务 {} 已提交，关闭客户端后服务器仍会取件。可在「3 查看任务」查看进度、暂停或取消。",
        created.job_id
    );
    if ui::confirm("现在查看服务端取件进度？", true)? {
        job_details(session, &created.job_id).await?;
    }
    Ok(())
}

fn unquote(input: &str) -> &str {
    for quote in ['\'', '"'] {
        if let Some(inner) = input
            .strip_prefix(quote)
            .and_then(|s| s.strip_suffix(quote))
        {
            return inner;
        }
    }
    input
}

fn detail_prompt(state: JobState) -> &'static str {
    match state {
        JobState::Ready => "1) 下载整个任务  0) 返回",
        JobState::Partial => "1) 下载剩余文件  0) 返回",
        JobState::Paused => "r) 继续  c) 取消任务  d) 删除任务记录  0) 返回",
        JobState::Failed | JobState::Canceled | JobState::Removed => "d) 删除任务记录  0) 返回",
        JobState::Queued | JobState::Fetching | JobState::Verifying => {
            "正在跟踪服务端取件。输入 p 暂停、c 取消任务，按回车确认输入。\n直接按回车只返回上级菜单。关闭客户端后，服务器仍会继续取件。"
        }
    }
}

async fn detail_input(api: &ApiClient, job: &mut JobStatusResponse) -> Result<String> {
    let prompt = detail_prompt(job.status);
    if !job.status.is_active() {
        return ui::read_line(prompt, Some("0"));
    }
    println!("{prompt}");
    let bar = fetch_progress_bar();
    let mut line = tokio::task::spawn_blocking(ui::read_input);
    let result = tokio::select! {
        biased;
        input = &mut line => {
            bar.finish_and_clear();
            return input?;
        }
        result = track_job(api, job, &bar) => result,
    };
    bar.finish_and_clear();
    // A blocking stdin read cannot be aborted. Reuse it for the new prompt so
    // it never consumes a later confirmation or a choice from the parent menu.
    if let Err(error) = result {
        eprintln!("实时跟踪中断：{error:#}。按回车返回。");
        line.await??;
        return Ok(String::new());
    }
    print_job_details(job);
    println!("{}  [回车返回]", detail_prompt(job.status));
    line.await?
}

#[derive(Debug, PartialEq, Eq)]
enum DetailChoice {
    Back,
    Control(JobControl),
    Download,
    Delete,
}

fn detail_choice(input: &str, state: JobState) -> Option<DetailChoice> {
    match input.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "q" => Some(DetailChoice::Back),
        "d" if state.can_remove() => Some(DetailChoice::Delete),
        "1" | "g" if matches!(state, JobState::Ready | JobState::Partial) => {
            Some(DetailChoice::Download)
        }
        key => control_key(key)
            .filter(|action| action.allowed(state))
            .map(DetailChoice::Control),
    }
}

async fn job_details(session: &Session, id: &str) -> Result<()> {
    loop {
        let mut job = read_job_status(&session.api, id).await?;
        print_job_details(&job);
        let input = detail_input(&session.api, &mut job).await?;
        match detail_choice(&input, job.status) {
            Some(DetailChoice::Back) => return Ok(()),
            Some(DetailChoice::Delete) => return remove_job_record(session, id, false).await,
            Some(DetailChoice::Download) => {
                return menu_download(session, id, &format!("共 {} 个文件", job.files.len())).await;
            }
            Some(DetailChoice::Control(action)) => control_job(session, id, action, false).await?,
            None => println!("请选择上方列出的操作。"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_paths_and_urls_only_lose_matching_outer_quotes() {
        assert_eq!(unquote(r#""D:\My Files\x.json""#), r"D:\My Files\x.json");
        assert_eq!(unquote("'/home/a b'"), "/home/a b");
        assert_eq!(
            unquote("https://example.org/a?x='1'"),
            "https://example.org/a?x='1'"
        );
    }

    #[test]
    fn row_actions_use_only_current_page_numbers() {
        assert_eq!(row_choice("2", 2), Some(Choice::Details(1)));
        assert_eq!(row_choice("d 2", 2), Some(Choice::Delete(1)));
        assert_eq!(row_choice("D1", 2), Some(Choice::Delete(0)));
        assert_eq!(row_choice("g 1", 2), Some(Choice::Download(0)));
        assert_eq!(
            row_choice("p 2", 2),
            Some(Choice::Control(JobControl::Pause, 1))
        );
        assert_eq!(
            row_choice("R1", 2),
            Some(Choice::Control(JobControl::Resume, 0))
        );
        assert_eq!(
            row_choice(" c  1 ", 2),
            Some(Choice::Control(JobControl::Cancel, 0))
        );
        for invalid in [
            "p", "r", "c", "c 0", "r 3", "p j_2", "c 1 2", "d", "d 0", "d 3", "d 1 2", "d j_4",
            "g0", "3", "中文",
        ] {
            assert_eq!(row_choice(invalid, 2), None);
        }
    }

    #[test]
    fn tracking_only_controls_active_jobs_on_explicit_input() {
        use DetailChoice::*;
        use JobControl::*;
        for state in [JobState::Queued, JobState::Fetching, JobState::Verifying] {
            assert_eq!(detail_choice("\n", state), Some(Back));
            assert_eq!(detail_choice("P", state), Some(Control(Pause)));
            assert_eq!(detail_choice("c", state), Some(Control(Cancel)));
            for input in ["r", "d", "p 2", "g"] {
                assert_eq!(detail_choice(input, state), None);
            }
        }
        assert_eq!(detail_choice("r", JobState::Paused), Some(Control(Resume)));
        assert_eq!(detail_choice("c", JobState::Paused), Some(Control(Cancel)));
        for state in [
            JobState::Paused,
            JobState::Canceled,
            JobState::Failed,
            JobState::Removed,
        ] {
            assert_eq!(detail_choice("d", state), Some(Delete));
            assert_eq!(detail_choice("g", state), None);
        }
        for state in [JobState::Ready, JobState::Partial] {
            assert_eq!(detail_choice("1", state), Some(Download));
            assert_eq!(detail_choice("d", state), None);
        }
        for state in [
            JobState::Ready,
            JobState::Partial,
            JobState::Canceled,
            JobState::Failed,
            JobState::Removed,
        ] {
            for input in ["p", "r", "c"] {
                assert_eq!(detail_choice(input, state), None);
            }
        }
    }

    #[test]
    fn cursor_history_supports_back_and_rejects_cycles() {
        let mut pages = PageHistory::default();
        assert!(!pages.back());
        assert!(pages.advance(Some("a".into())).unwrap());
        assert!(pages.advance(Some("b".into())).unwrap());
        assert!(pages.advance(Some("a".into())).is_err());
        assert_eq!(pages.number(), 3);
        assert!(pages.back());
        assert_eq!(pages.cursor(), Some("a"));
        assert!(pages.advance(Some("b".into())).unwrap());
        assert!(!pages.advance(None).unwrap());
    }
}
