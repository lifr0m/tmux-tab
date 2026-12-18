mod client;
mod logclean;
mod proto;
mod server;
mod util;

const HELP: &str = "\
tab: terminal sessions and windows that survive a server reboot

Commands:
  tab new NAME            create a session and attach to it
  tab new -d NAME         create a session without attaching
  tab attach NAME         attach to a session (short: tab a NAME)
  tab ls                  list sessions and windows (▶ = running command)
  tab kill NAME           close a session and all its windows
  tab log NAME[:N]        view the log of window N (default: active window), with search
  tab save NAME[:N] FILE  save the full log of a window to a file
  tab delay NAME[:N] TIME after a reboot, start window N's command TIME later (30s, 2m, 1h; 0 = off)
  tab install             start on boot (run once)
  tab uninstall           do not start on boot
  tab help                this help

Inside a session press Ctrl+X, then:
  c  new window           n / p  next / previous window    0-9  window by number
  l  last window          ,      rename window             x    kill window
  [  view log, search     ]      save log to file          w    all sessions and windows
  ( ) prev / next session $      rename session            d    detach
  t  start delay after reboot for this window
  Ctrl+X again sends Ctrl+X to the program.
Keys also work in the Russian keyboard layout. Closing the terminal or SSH = detach.

After a reboot all sessions and windows come back in the same directories. A command is
started again only if it was running at shutdown (not if it was stopped with Ctrl+C or
had exited by itself). With a start delay (Ctrl+X t, tab delay) the window comes back at once
and its command starts that much later; Ctrl+C in the window during the wait cancels it.
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let code = match a.as_slice() {
        [] | ["help" | "-h" | "--help"] => {
            print!("{HELP}");
            0
        }
        ["new", "-d", name] | ["new", name, "-d"] => client::cmd_new(name, true),
        ["new", name] => client::cmd_new(name, false),
        ["attach" | "a", name] => client::cmd_attach(name),
        ["ls"] => client::cmd_ls(),
        ["kill", name] => client::cmd_kill(name),
        ["log", spec] => client::cmd_log(spec),
        ["save", spec, file] => client::cmd_save(spec, file),
        ["delay", spec, value] => client::cmd_delay(spec, value),
        ["install"] => client::cmd_install(),
        ["uninstall"] => client::cmd_uninstall(),
        ["server"] => server::run(),
        [cmd, ..] => {
            let usage = match *cmd {
                "new" => "tab new NAME  or  tab new -d NAME",
                "attach" | "a" => "tab attach NAME",
                "kill" => "tab kill NAME",
                "log" => "tab log NAME[:N]",
                "save" => "tab save NAME[:N] FILE",
                "delay" => "tab delay NAME[:N] TIME   (TIME: 30, 30s, 2m, 1h; 0 = off)",
                _ => "",
            };
            if usage.is_empty() {
                eprintln!("tab: unknown command \"{cmd}\". All commands: tab help");
            } else {
                eprintln!("tab: usage: {usage}");
            }
            2
        }
    };
    std::process::exit(code);
}
