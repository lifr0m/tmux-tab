mod client;
mod logclean;
mod proto;
mod server;
mod util;

const HELP: &str = "\
tab — сессии и окна в терминале, которые переживают перезагрузку сервера

Команды:
  tab new ИМЯ            создать сессию и подключиться к ней
  tab new -d ИМЯ         создать сессию, не подключаясь
  tab attach ИМЯ         подключиться к сессии (коротко: tab a ИМЯ)
  tab ls                 сессии и окна (▶ — что запущено)
  tab kill ИМЯ           закрыть сессию со всеми окнами
  tab log ИМЯ[:N]        лог окна N (без N — активного): листать, искать
  tab save ИМЯ[:N] ФАЙЛ  сохранить весь лог окна в файл
  tab install            включить автозапуск после перезагрузки (один раз)
  tab uninstall          выключить автозапуск
  tab help               эта справка

Внутри сессии: Ctrl+X, затем
  c  новое окно            n / p  следующее / предыдущее    0-9  окно по номеру
  l  прошлое окно          ,      переименовать окно         x    закрыть окно
  [  лог окна и поиск      ]      сохранить лог в файл       w    все сессии и окна
  (  )  пред./след. сессия $      переименовать сессию       d    отключиться
  Ctrl+X ещё раз — отправить Ctrl+X программе.
Клавиши работают и в русской раскладке. Закрыть терминал/SSH — то же, что отключиться.

После перезагрузки поднимаются все сессии и окна в тех же папках. Команда запускается снова,
только если она работала в момент выключения (если её остановили через Ctrl+C или она
завершилась сама — не запускается).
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
        ["install"] => client::cmd_install(),
        ["uninstall"] => client::cmd_uninstall(),
        ["server"] => server::run(),
        [cmd, ..] => {
            let usage = match *cmd {
                "new" => "tab new ИМЯ  или  tab new -d ИМЯ",
                "attach" | "a" => "tab attach ИМЯ",
                "kill" => "tab kill ИМЯ",
                "log" => "tab log ИМЯ[:N]",
                "save" => "tab save ИМЯ[:N] ФАЙЛ",
                _ => "",
            };
            if usage.is_empty() {
                eprintln!("tab: неизвестная команда «{cmd}». Все команды: tab help");
            } else {
                eprintln!("tab: использование: {usage}");
            }
            2
        }
    };
    std::process::exit(code);
}
