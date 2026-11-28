#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    // 单实例闸门提前到 main 第一行（早于 run()）：已有实例在跑时，本进程把 argv 转发给它后
    // 立即退出，不再起第二套界面——对应原版 main.cpp 的 QLocalSocket 转发分支。app_id 必须
    // 与 run.rs 的 `App::single_instance` 完全一致，且此后不得再调旧的
    // utils::single_instance::acquire（会撞上本进程自己持有的锁，把自己误判成二次实例）。
    if windui::claim_instance("LANShare-RS") == windui::InstanceRole::Handoff {
        return;
    }
    LANShare_RS::app::run();
}

