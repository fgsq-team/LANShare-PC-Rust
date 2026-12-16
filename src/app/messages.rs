//! 气泡的本地操作：删除、标已读、清空会话（合并流里的副本一并撤掉）。

use std::path::PathBuf;

use crate::model::{self, Message, Status};

use crate::app::{ChatApp, ChatMode};

/// 一条文件消息在本机的落盘信息，供「删除文件」确认框与删除动作共用。
pub(super) struct Deletable {
    /// 协议 `fileId`：历史库按它软删记录。
    pub file_id: String,
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
}

impl ChatApp {
    pub(super) fn delete_message(&mut self, id: u64) {
        // 同一条消息在会话窗口与合并流里是两个界面 id，按逻辑键两边一起删，
        // 否则合并视图（默认模式）里点删除看不到任何效果。
        let Some(target) = self.all_messages().find(|message| message.id == id).cloned() else { return };
        // 与原版一致：删除进行中的气泡先取消那条传输。
        if target.status == Status::Ongoing {
            if let Some(element) = target.file() {
                self.engine.cancel(&element.id);
            }
        }
        for conversation in &mut self.conversations {
            conversation.messages.retain(|message| !Self::same_message(message, &target));
        }
        // 合并流（默认模式）存的是另一份副本，按同一逻辑键一并删，否则点删除看不到效果。
        self.merged.retain(|item| !Self::same_message(&item.message, &target));
        self.touch();
    }

    /// 两条气泡是不是同一条逻辑消息：文件按协议 fileId；文本没有协议 id，按
    /// （秒级时刻, 方向, 正文）——与合并流去重群发副本用的是同一组键，群发副本一并清除。
    pub(super) fn same_message(left: &Message, right: &Message) -> bool {
        match (left.file(), right.file()) {
            (Some(a), Some(b)) => a.id == b.id,
            (None, None) => match (&left.content, &right.content) {
                (model::Content::Text(a), model::Content::Text(b)) => {
                    left.side == right.side && left.at / 1000 == right.at / 1000 && a == b
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// 「删除文件」要动的那一份本机文件。字段是从气泡里现查出来的快照，
    /// 只在确认那一刻取一次，不做缓存。
    pub(super) fn deletable(&self, id: u64) -> Option<Deletable> {
        let element = self.all_messages().find(|message| message.id == id)?.file()?;
        if element.path.as_os_str().is_empty() || (element.is_dir && !element.received) {
            return None;
        }
        Some(Deletable {
            file_id: element.id.clone(),
            path: element.path.clone(),
            name: element.name.clone(),
            is_dir: element.is_dir,
        })
    }

    /// 删除本机文件与这条消息。
    ///
    /// 顺序是**先删文件、后撤记录**：文件被占用或没权限时把消息留着，用户看得见那条记录
    /// 才知道要去处理什么；反过来只剩一个点开打不开的坏气泡，反而像是程序把东西弄丢了。
    /// 文件已经不在了算成功——那正是想要的状态，顺带把失联的历史记录一起撤掉。
    pub(super) fn delete_message_with_file(&mut self, target: &Deletable, id: u64) -> Result<(), String> {
        let error = if target.is_dir {
            std::fs::remove_dir_all(&target.path).err()
        } else {
            match std::fs::remove_file(&target.path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                other => other.err(),
            }
        };
        if let Some(error) = error {
            return Err(format!("删除失败：{error}"));
        }
        self.engine.remove_history(&target.file_id);
        self.delete_message(id);
        Ok(())
    }

    pub(super) fn mark_read(&mut self, id: u64) {
        if let Some(conversation) = self.find_mut(id) {
            conversation.unread = 0;
            self.touch();
        }
    }

    pub(super) fn mark_all(&mut self) {
        for conversation in &mut self.conversations {
            conversation.unread = 0;
        }
        self.touch();
    }

    /// 清空一个会话的消息。与原版同口径：**先落库再清内存**，合并流里那台设备的副本一并撤掉。
    ///
    /// 只清内存窗口不算清空：历史库还在，往上翻一页或重启都会把「已清空」的消息
    /// 一页页拉回来，看上去就是清空没生效。
    pub(super) fn clear_chat(&mut self, id: u64) {
        crate::utils::trace_log::trace(&format!("clear_chat id={id}"));
        let Some(conversation) = self.find_mut(id) else { return };
        let uuid = conversation.device.uuid.clone();
        // 与原版一致：进行中的传输先取消，否则后台还在往一个已清空的会话里写文件、
        // 气泡又会被收尾事件追回来。
        let ongoing: Vec<String> = conversation
            .messages
            .iter()
            .filter(|message| message.status == Status::Ongoing)
            .filter_map(|message| message.file().map(|file| file.id.clone()))
            .collect();
        conversation.messages.clear();
        // 清空即到头：游标与「库里还有更早」一起归零，顶部探针随之不再挂上。
        conversation.has_more_history = false;
        conversation.history_cursor = 0;
        conversation.unread = 0;
        for file_id in ongoing {
            self.engine.cancel(&file_id);
        }
        self.engine.clear_history(&uuid);
        self.purge_merged_of(&uuid);
        self.touch();
    }

    /// 清空全部消息：取消进行中的传输，撤掉所有会话与合并流副本，并软删整个历史库。
    pub(super) fn clear_all(&mut self) {
        crate::utils::trace_log::trace("clear_all");
        let mut ongoing: Vec<String> = self
            .all_messages()
            .filter(|message| message.status == Status::Ongoing)
            .filter_map(|message| message.file().map(|file| file.id.clone()))
            .collect();
        ongoing.sort();
        ongoing.dedup();
        for file_id in ongoing {
            self.engine.cancel(&file_id);
        }
        for conversation in &mut self.conversations {
            conversation.messages.clear();
            conversation.has_more_history = false;
            conversation.history_cursor = 0;
            conversation.unread = 0;
        }
        self.engine.clear_all_history();
        self.merged.clear();
        self.merged_cursor = 0;
        self.merged_has_more = false;
        self.merged_loaded = false;
        if self.mode == ChatMode::Merged {
            self.ensure_merged_loaded();
        }
        self.touch();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lanshare::config::Config;
    use crate::lanshare::device::Device;
    use crate::lanshare::Engine;
    use crate::model::Side;
    use std::sync::Arc;

    /// 不碰真机历史库、不起网络服务的状态机。
    fn app_for_test() -> ChatApp {
        let mut config = Config::default();
        config.save_message = false;
        ChatApp::from_engine(&Arc::new(Engine::for_test(config)))
    }

    fn peer(uuid: &str, ip: &str) -> Device {
        Device { ip: ip.into(), port: 5856, name: uuid.into(), uuid: uuid.into(), ..Default::default() }
    }

    /// 清空一台会话必须同时撤掉合并流里那台设备的副本：合并模式是默认视图，
    /// 只清会话窗口的话「清空消息」点下去画面根本不动。
    #[test]
    fn clear_chat_also_purges_the_merged_feed() {
        let mut app = app_for_test();
        let a = app.ensure(&peer("uuid-a", "10.0.0.9"));
        let b = app.ensure(&peer("uuid-b", "10.0.0.8"));
        // 走真实的 `attach`：会话窗口与合并流各存一份副本，副本的设备归属也由它带上。
        app.merged_loaded = true;
        app.attach(a, Message::text(Side::Peer, "甲一", 1, false), false);
        app.attach(a, Message::text(Side::Peer, "甲二", 2, false), false);
        app.attach(b, Message::text(Side::Peer, "乙一", 3, false), false);
        app.merged_cursor = 1;
        app.merged_has_more = true;

        app.clear_chat(a);

        let owners: Vec<&str> = app.merged.iter().map(|item| item.device_id.as_str()).collect();
        assert_eq!(owners, ["uuid-b"], "合并流里只该留下另一台设备的副本: {owners:?}");
        assert_eq!(app.merged_cursor, 3, "游标重锚到残留的头部");
        assert!(app.merged_loaded, "残留非空就不能重新装首屏，否则下次进合并模式会叠出一屏重复行");
        let conversation = app.find(a).unwrap();
        assert!(conversation.messages.is_empty());
        assert!(!conversation.has_more_history, "清空即到头，不该再挂顶部探针");
        assert_eq!(conversation.history_cursor, 0);
        assert_eq!(app.find(b).unwrap().messages.len(), 1, "另一台会话不受影响");
    }

    /// 合并流被清干净时要连「首屏已拉」一起复位：`ensure_merged_loaded` 只追加不清空，
    /// 留着旧标记下次进合并模式就会在残留之上叠一页。
    #[test]
    fn clearing_the_whole_merged_feed_arms_a_fresh_first_page() {
        let mut app = app_for_test();
        let a = app.ensure(&peer("uuid-a", "10.0.0.9"));
        app.merged_loaded = true;
        app.attach(a, Message::text(Side::Peer, "唯一一条", 1, false), false);

        app.clear_chat(a);

        assert!(app.merged.is_empty(), "合并流里那台设备的副本要一起没");
        assert_eq!(app.merged_cursor, 0);
        assert!(!app.merged_has_more);
        assert_eq!(app.find(a).unwrap().messages.len(), 0);
    }

    /// 全部清空要覆盖每个会话、未读与分页状态，合并流里的无主旧行也不能漏。
    #[test]
    fn clear_all_empties_every_feed_and_rearms_live_merged_messages() {
        let mut app = app_for_test();
        app.mode = ChatMode::Merged;
        let a = app.ensure(&peer("uuid-a", "10.0.0.9"));
        let b = app.ensure(&peer("uuid-b", "10.0.0.8"));
        app.merged_loaded = true;
        app.attach(a, Message::text(Side::Peer, "甲一", 1, false), true);
        app.attach(b, Message::text(Side::Peer, "乙一", 2, false), true);
        app.merged.push(crate::model::MergedItem {
            message: Message::text(Side::Peer, "无主旧行", 3, false),
            name: "散客".to_owned(),
            mode: 0,
            device_id: String::new(),
        });
        app.merged_cursor = 1;
        app.merged_has_more = true;
        for id in [a, b] {
            let conversation = app.find_mut(id).unwrap();
            conversation.unread = 2;
            conversation.has_more_history = true;
            conversation.history_cursor = 1;
        }

        app.clear_all();

        assert_eq!(app.conversations.len(), 2, "设备会话本身要保留");
        for conversation in &app.conversations {
            assert!(conversation.messages.is_empty());
            assert_eq!(conversation.unread, 0);
            assert!(!conversation.has_more_history);
            assert_eq!(conversation.history_cursor, 0);
        }
        assert!(app.merged.is_empty());
        assert_eq!(app.merged_cursor, 0);
        assert!(!app.merged_has_more);
        assert!(app.merged_loaded, "合并模式清空后要重新装载空首屏，继续接收实时消息");

        app.attach(a, Message::text(Side::Mine, "清空后的新消息", 4, false), false);
        assert_eq!(app.merged.len(), 1, "实时消息仍应进入合并流");
    }

    /// 合并（全部设备）流里每一条收到的气泡都得标上自己那台会话的号：点头像与昵称就是靠它
    /// 跳回那台的分设备会话。标错就会跳到别的设备上去，所以本机发出的、以及旧库里那两个
    /// 无主的行（uuid 为空、会话已经没了）一律留 `None`——跳不过去就别给入口。
    #[test]
    fn merged_rows_carry_the_conversation_to_jump_to() {
        let mut app = app_for_test();
        let a = app.ensure(&peer("uuid-a", "10.0.0.9"));
        app.merged_loaded = true;
        app.attach(a, Message::text(Side::Peer, "甲一", 1, false), false);
        app.attach(a, Message::text(Side::Mine, "群发一条", 2, false), false);
        for (at, uuid) in [(3, ""), (4, "uuid-gone")] {
            app.merged.push(crate::model::MergedItem {
                message: Message::text(Side::Peer, "收的一条", at, false),
                name: "散客".to_owned(),
                mode: 0,
                device_id: uuid.to_owned(),
            });
        }

        let rows = crate::views::state::merged_rows(&app);
        let targets: Vec<Option<u64>> = rows.iter().map(|row| row.bubble.target).collect();
        assert_eq!(targets, [Some(a), None, None, None], "只有收到的、且那台会话还在的行才带得上会话号: {targets:?}");
    }

    /// 每个用例一个临时目录：并行跑的两个测试不能共用，否则收尾清理会互相删掉对方的文件。
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lanshare-delete-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 装一条「已落盘的收来的单文件」气泡，返回界面 id。`from_entry` 里 `is_dir` 恒为 false，
    /// 文件夹那一档要在调用处用 `file_mut` 改。
    fn file_bubble(app: &mut ChatApp, conv: u64, path: &PathBuf) -> u64 {
        let entry = crate::lanshare::db::Entry {
            id: "file-1".to_owned(),
            kind: crate::lanshare::db::TYPE_FILE,
            is_file: true,
            message: path.file_name().unwrap().to_string_lossy().into_owned(),
            file_path: path.to_string_lossy().into_owned(),
            completed: true,
            progress: 100,
            received: true,
            time_stamp: 1,
            ..Default::default()
        };
        app.merged_loaded = true;
        app.attach(conv, Message::from_entry(&entry), false);
        app.find(conv).unwrap().messages[0].id
    }

    /// 「删除文件」的顺序是先动磁盘、后撤记录，两边（会话窗口与合并流副本）一起没。
    #[test]
    fn delete_file_removes_the_local_copy_and_both_bubbles() {
        let dir = temp_dir("ok");
        let path = dir.join("报告.txt");
        std::fs::write(&path, b"x").unwrap();
        let mut app = app_for_test();
        let a = app.ensure(&peer("uuid-a", "10.0.0.9"));
        let id = file_bubble(&mut app, a, &path);

        let target = app.deletable(id).expect("落盘的单文件该给出删除入口");
        app.delete_message_with_file(&target, id).unwrap();

        assert!(!path.exists(), "本机那份文件要真的被删掉");
        assert!(app.find(a).unwrap().messages.is_empty(), "会话窗口里的气泡要撤走");
        assert!(app.merged.is_empty(), "合并流里那份副本要一起撤走");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 文件删不掉时保留消息：反过来的话用户只剩一个点开打不开的坏气泡，
    /// 看上去像程序把东西弄丢了，也就不知道要去处理什么。
    #[test]
    fn delete_file_keeps_the_bubble_when_the_disk_delete_fails() {
        let dir = temp_dir("fail");
        let mut app = app_for_test();
        let a = app.ensure(&peer("uuid-a", "10.0.0.9"));
        // 路径指向一个目录、但按单文件删：`remove_file` 在 Windows 与 Unix 上都会失败。
        let id = file_bubble(&mut app, a, &dir);
        let target = app.deletable(id).expect("有路径就该给出删除入口");

        let error = app.delete_message_with_file(&target, id).unwrap_err();
        assert!(error.starts_with("删除失败："), "要如实报出失败原因: {error}");
        assert_eq!(app.find(a).unwrap().messages.len(), 1, "删不掉就不该把消息撤走");
        assert_eq!(app.merged.len(), 1, "合并流那份也留着");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 文件已经不在了算成功：那正是想要的状态，顺带把失联的历史记录撤掉。
    #[test]
    fn delete_file_still_purges_a_record_whose_file_is_already_gone() {
        let dir = temp_dir("gone");
        let path = dir.join("已移走.txt");
        let mut app = app_for_test();
        let a = app.ensure(&peer("uuid-a", "10.0.0.9"));
        let id = file_bubble(&mut app, a, &path);
        let target = app.deletable(id).unwrap();

        app.delete_message_with_file(&target, id).unwrap();

        assert!(app.find(a).unwrap().messages.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 发出去的文件夹指向用户自己的目录：递归删不可恢复，这一档只给「删除」把消息撤走。
    #[test]
    fn delete_file_is_offered_only_for_received_folders() {
        let dir = temp_dir("folder");
        let mut app = app_for_test();
        let a = app.ensure(&peer("uuid-a", "10.0.0.9"));
        let id = file_bubble(&mut app, a, &dir);
        // `deletable` 按界面 id 现查，会话与合并流是两份副本；改归属字段时要两边一起改，
        // 否则查到的可能是没改过的那一份。这里只关心会话那一份，把副本撤掉更直白。
        app.merged.clear();
        {
            let message = app.find_mut(a).unwrap().messages.first_mut().unwrap();
            let element = message.file_mut().unwrap();
            element.is_dir = true;
            element.received = false;
        }
        assert!(app.deletable(id).is_none(), "发出端的文件夹不该给删除文件入口");

        app.find_mut(a).unwrap().messages.first_mut().unwrap().file_mut().unwrap().received = true;
        assert!(app.deletable(id).is_some(), "收来的文件夹落在本机保存目录，可以给");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
