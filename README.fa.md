# راهنمای فارسی FSC

[English](README.md) · [نسخه‌ها](https://github.com/soarbyte/fsc/releases)

## نصب تک‌خطی

Linux / macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/soarbyte/fsc/main/install.sh | sh
```

Windows PowerShell:

```powershell
irm https://raw.githubusercontent.com/soarbyte/fsc/main/install.ps1 | iex
```

نصب‌کننده معماری را تشخیص می‌دهد، checksum را بررسی می‌کند و بدون نیاز به مدیر سیستم نصب می‌کند. در Unix محل پیش‌فرض `~/.fsc/bin` و در Windows محل پیش‌فرض `%LOCALAPPDATA%\fsc\bin` است. برای نصب نسخهٔ مشخص از `FSC_VERSION` و برای محل دلخواه از `FSC_INSTALL` استفاده کنید.

در هاست اشتراکی ممکن است اجرای برنامه در `/tmp` ممنوع باشد. نصب‌کنندهٔ Unix فقط دانلود و استخراج را آنجا انجام می‌دهد و باینری را در فایل موقتِ مسیر نصب بررسی می‌کند؛ نسخهٔ قبلی بعد از موفقیت این بررسی جایگزین می‌شود. اگر اجرای برنامه در مسیر نصب هم رد شد، از پشتیبانی هاست مسیر مجاز نصب را بپرسید.

عامل اجرای فرمان مستقیم با Rust، برای دسترسی دادن به ابزار AI با همان مجوزهای کاربرِ شل. سرور واسط جداگانه ندارد. روی Linux، macOS و Windows اجرا می‌شود. در Windows فرمان‌ها با PowerShell اجرا می‌شوند.

## ساخت و راهنما

```sh
cargo build --release --locked
./target/release/fsc --help
./target/release/fsc runner --help
./target/release/fsc runner create --help
./target/release/fsc connect --help
```

در مثال‌های بعد فرض شده `fsc` در `PATH` قرار گرفته است.

## runner با دامنهٔ موجود

```sh
fsc runner create \
  --name deply_runner \
  --port 30653 \
  --ttl 300 \
  --transport wss \
  --domain wss://runner.soarbyte.ir \
  --daemon
```

خروجی استاندارد فقط لینک اتصال است:

```text
fsc://runner.soarbyte.ir/deply_runner/<64-character-token>
```

`--port` پورت داخلی است؛ `--domain` مبدأ عمومیِ از قبل متصل‌شده به آن است. در این حالت listener پیش‌فرض `127.0.0.1:30653` است و وب‌سرور فعلی TLS را خاتمه می‌دهد. دستور FSC تنظیمات DNS، فایروال یا وب‌سرور را تغییر نمی‌دهد. مسیرهای `/v1/` برای WebSocket و `/tus/` برای آپلود باید به همان listener برسند. نمونهٔ Nginx در [examples/nginx.conf](examples/nginx.conf) است.

بدون `--domain`، لینک از IP و پورت listener ساخته می‌شود. در محیط NAT، IP عمومی را با `--host` بدهید؛ تشخیص خودکار فقط IP مسیر محلی را پیدا می‌کند.

## مدیریت runner

```sh
fsc runner list
fsc runner list --json
fsc runner stop --name deply_runner
fsc runner start --name deply_runner
fsc runner start --name deply_runner --foreground
fsc runner remove --name deply_runner
```

بدون `--ttl`، runner محدودیت زمانی ندارد و تا توقف دستی، خروج فرایند یا خاموش‌شدن سیستم می‌ماند. `--daemon` برنامه را از ترمینال جدا می‌کند؛ سرویس شروع خودکار هنگام بوت نصب نمی‌کند.

`start` پیش‌فرض در پس‌زمینه اجرا می‌شود، تنظیمات ذخیره‌شده را می‌خواند و توکن جدید می‌دهد. مدت TTL ذخیره‌شده از شروع مجدد محاسبه می‌شود. `stop` کانال کنترل loopback همان runner را با nonce مخصوص فرایند صدا می‌زند؛ PID به‌تنهایی ملاک توقف نیست. `remove` ابتدا runner را متوقف و سپس تنظیمات آن را حذف می‌کند؛ فایل‌های آپلودشدهٔ کامل باقی می‌مانند. نام‌ها باید یکتا باشند؛ برای runner ثبت‌شده از `start` استفاده کنید.

تنظیمات پیش‌فرض در Unix در `$XDG_STATE_HOME/fsc` یا `~/.local/state/fsc` و در Windows در `%LOCALAPPDATA%\fsc` قرار می‌گیرند. تغییر محل:

```sh
fsc --state-dir ./private-state runner list
# یا متغیر محیطی FSC_STATE_DIR
```

در Unix دایرکتوری وضعیت باید متعلق به همان کاربر و دارای مجوز `0700` باشد؛ در Windows از دایرکتوری پروفایل کاربر و مجوزهای ارث‌برده‌شدهٔ آن استفاده می‌شود. کانال کنترل فقط روی loopback باز است و nonce مخصوص فرایند را بررسی می‌کند. `list` لینک یا توکن اتصال را نمایش نمی‌دهد.

## transportهای قابل انتخاب

| گزینه | فرمان‌ها و دانلود | آپلود tus | پیش‌نیاز |
|---|---|---|---|
| `wss` | WebSocket روی TLS | HTTPS | دامنه و وب‌سرور موجود، یا گواهی مستقیم |
| `tls` | فریم‌های FSC روی TLS/TCP | HTTPS روی همان پورت | گواهی و کلید |
| `tcp` | فریم‌های FSC روی TCP بدون رمزنگاری | HTTP روی همان پورت | پیش‌فرض مناسب loopback |
| `udp` | QUIC روی UDP با TLS داخلی | HTTPS روی TCP با همان شمارهٔ پورت | گواهی، دسترسی به UDP و TCP |

`--protocol` نام جایگزین `--transport` است. پیش‌فرض `wss` است. نوع transport داخل لینک ثبت می‌شود و کلاینت آن را انتخاب می‌کند. در حالت QUIC، نسخهٔ فعلی یک جریان دوطرفهٔ QUIC دارد و فرمان‌ها داخل همان جریان multiplex می‌شوند. HTTP/3 و UDP خام پیاده نشده‌اند.

```sh
# TCP محلی
fsc runner create --name local --transport tcp --bind 127.0.0.1 --daemon

# TLS مستقیم با IP:PORT؛ گواهی باید برای IP یا hostname تبلیغ‌شده معتبر باشد
fsc runner create --name direct --transport tls --port 30653 \
  --host 203.0.113.10 --tls-cert cert.pem --tls-key key.pem --daemon

# QUIC؛ آپلود همچنان روی HTTPS/TCP همان شمارهٔ پورت است
fsc runner create --name quic --transport udp --port 30653 \
  --host 203.0.113.10 --tls-cert cert.pem --tls-key key.pem --daemon
```

برای دامنه در حالت‌های دیگر، scheme باید هم‌نام transport باشد: `tls://host`، `tcp://host` یا `udp://host`. پیش‌فرض پورت عمومی TLS/QUIC برابر 443 و TCP برابر 80 است؛ پورت عمومی متفاوت را در دامنه بنویسید. HTTP reverse proxy معمولی مخصوص WSS است؛ TLS خام و QUIC به مسیریابی سازگار با همان transport نیاز دارند.

TCP عمومی فقط با `--allow-insecure` در هر دو سمت مجاز می‌شود؛ در آن حالت توکن و فرمان‌ها رمزنگاری نمی‌شوند. WebSocket بدون TLS فقط برای توسعه با `--local-plaintext` روی IP loopback فراهم است.

## اتصال AI و اجرای هم‌زمان

```sh
fsc connect --link 'fsc://runner.soarbyte.ir/deply_runner/TOKEN'

fsc connect --link-file ./runner.link \
  --exec 'pwd' \
  --exec 'ls -la'
```

در حالت اول، کلاینت از stdin پیام‌های JSON خطی می‌خواند؛ یک شل تعاملی با PTY نیست. برای مثال:

```sh
printf '%s\n' \
  '{"op":"exec","id":1,"command":"pwd"}' \
  '{"op":"exec","id":2,"command":"ls -la","timeout_secs":30}' \
  | fsc connect --link-file ./runner.link
```

لغو فرمان فعال با `{"op":"cancel","id":2}` انجام می‌شود. خروجی، stderr و نتیجهٔ هر فرمان شناسهٔ مستقل دارند. EOF ورودی باعث می‌شود کلاینت بعد از تمام‌شدن درخواست‌های ارسال‌شده خارج شود. خطای فرمان یا انتقال، کد خروج غیرصفر می‌دهد. `FSC_LINK` و `--link-file` جایگزین `--link` هستند تا توکن در آرگومان فرایند قرار نگیرد. فایل لینک را خصوصی نگه دارید.

پیش‌فرض‌ها: ۱۶ فرمان هم‌زمان، ۴ انتقال فایل فعال، ۱۶ اتصال و سقف ۶۴ GiB برای هر آپلود. با `--max-jobs`، `--max-transfers`، `--max-connections` و `--max-upload-bytes` قابل تغییرند. دانلود و خروجی فرمان قطعه‌ای‌اند؛ صف ارسال محدود است. آپلودها مسیر HTTP جداگانه دارند تا ارسال فایل به همان صف خروجی فرمان وابسته نباشد.

## آپلود resumable با tus

```sh
fsc connect --link-file ./runner.link \
  --upload ./build.tar \
  --to build.tar \
  --resume-state ./build.resume.json
```

بعد از قطع اینترنت، همان دستور را اجرا کنید. کلاینت با `HEAD` offset واقعی سرور را می‌گیرد و با `PATCH` از همان‌جا ادامه می‌دهد. قطع وسط یک PATCH هم پشتیبانی می‌شود. هنگام قطع شبکه، کلاینت تا ۸ بار تلاش می‌کند؛ پس از خروج هم فایل وضعیت باقی می‌ماند. اگر `--resume-state` ندهید، کنار فایل مبدأ یک فایل با پسوند `.fsc-resume.json` ساخته می‌شود. این فایل توکن اتصال را ذخیره نمی‌کند.

هر PATCH کلاینت حداکثر ۴ MiB است؛ کل فایل در RAM بارگذاری نمی‌شود. برای تشخیص عوض‌شدن فایل، مبدأ پیش از ارسال SHA-256 می‌شود و در پایان، سرور فایل کامل را بررسی می‌کند. این دو مرحلهٔ خواندن اضافی در زمان انتقال نهایی اثر دارند. فایل نهایی بعد از بررسی اندازه و digest با روش بدون overwrite ثبت می‌شود. فایل موجود جایگزین نمی‌شود؛ دایرکتوری مقصد باید از قبل وجود داشته باشد.

سرور، tus 1.0 core و extension ساخت آپلود را پشتیبانی می‌کند؛ extension انقضا فقط برای runner دارای TTL اعلام می‌شود. metadata با کلید `path` یا `filename` مقصد نسبی را مشخص می‌کند. کلید اختیاری `sha256` بررسی کل فایل را فعال می‌کند؛ این کلید، extension استاندارد checksum نیست. جزئیات در [PROTOCOL.md](PROTOCOL.md) است.

ادامهٔ آپلود تا وقتی همان فرایند runner و توکن آن فعال‌اند ممکن است. توقف، انقضای TTL یا restart، نشست‌های tus ناقص را پایان می‌دهد. پایداری آپلود در برابر restart سرور هنوز پیاده نشده است. توقف عادی فایل‌های موقت ناقص را حذف می‌کند؛ بعد از `SIGKILL` یا خرابی سیستم ممکن است فایل `.fsc-upload-*` برای پاک‌سازی دستی باقی بماند. حداکثر ۱۲۸ منبع آپلود در حافظه نگه داشته می‌شود؛ رسید منابع کامل‌شده در صورت نیاز جا را به منابع جدید می‌دهد.

## دانلود

```sh
fsc connect --link-file ./runner.link --download build.tar --output ./copy.tar
```

دانلود به فایل موقت نوشته و بعد از بررسی اندازه و SHA-256 ثبت می‌شود. ادامهٔ دانلود پس از قطع اتصال هنوز پیاده نشده است. برای CA خصوصی در اتصال مستقیم، `--ca-cert ca.pem` را بدهید؛ بررسی گواهی و hostname غیرفعال نمی‌شود.

## محدودهٔ اجرا

runner با همان UID و محدودیت‌های محیطی فرایند اجرا می‌شود. `--root` مسیر کاری پیش‌فرض و مبنای مسیر انتقال فایل است؛ sandbox اجرای فرمان نیست. دسترسی فایل و فرمان به عاملِ دارندهٔ لینک واگذار می‌شود. فرمان‌ها در Unix با `/bin/sh -c` و در Windows با PowerShell بدون profile و با stdin بسته اجرا می‌شوند؛ در Windows از Job Object برای بستن فرایندهای زیرمجموعه استفاده می‌شود. قطع اتصال کنترل، لغو، توقف و TTL فرایندهای گروه همان فرمان را متوقف می‌کنند؛ برنامه‌ای که عمداً از آن گروه جدا شود به مهار در سطح سیستم‌عامل نیاز دارد. فرمان‌های دارای اثر جانبی خودکار دوباره اجرا نمی‌شوند.

## بررسی و اندازه‌گیری

```sh
cargo test --locked
cargo clippy --all-targets -- -D warnings
python3 scripts/bench.py --binary ./target/release/fsc --size-mib 128
```

تست‌ها به loopback TCP/UDP و ابزار `openssl` برای ساخت گواهی موقت نیاز دارند. تست‌ها شامل اجرای هم‌زمان، قطع وسط PATCH، ادامهٔ آپلود، فایل چندقطعه‌ای، دانلود، رد گواهی نامعتبر، هر چهار transport، TTL، لغو، daemon و چرخهٔ list/stop/start/remove هستند. بنچمارک محلی شامل زمان hashing، sync و راه‌اندازی کلاینت است؛ سرعت اینترنت یا محیط سی‌پنل را تضمین نمی‌کند.

در اجرای محلی نسخهٔ release روی macOS/arm64، انتقال فایل ۱۲۸ MiB با TCP loopback و tus روی HTTP این نتیجه را داد؛ hash مبدأ، فایل سرور و دانلود برابر بودند:

| عملیات | زمان | سرعت محلی |
|---|---|---|
| آپلود | 0.7188 ثانیه | 178.08 MiB/s |
| دانلود | 0.2729 ثانیه | 469.04 MiB/s |

۱۷ تست (۷ واحد و ۱۰ یکپارچه) و بررسی `clippy` بدون هشدار عبور کرده‌اند. انتشارهای GitHub شامل Linux، macOS و Windows برای x64 و arm64 هستند.

مراجع پیاده‌سازی: [tus 1.0](https://tus.io/protocols/resumable-upload)، [WebSocket](https://www.rfc-editor.org/rfc/rfc6455.html)، [QUIC](https://www.rfc-editor.org/rfc/rfc9000.html)، [Quinn](https://docs.rs/quinn/latest/quinn/struct.Endpoint.html)، [Nginx WebSocket proxying](https://nginx.org/en/docs/http/websocket.html).
