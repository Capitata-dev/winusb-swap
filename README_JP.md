<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/winusb-swap-logotype-dark.svg">
    <img src="docs/assets/winusb-swap-logotype.svg" alt="winusb-swap" width="380">
  </picture>
</p>

<p align="center">
  1 つの USB デバイスに、アプリが必要とする間だけ WinUSB を割り当てます。<br>
  Windows 標準のドライバーを使うため、ドライバー本体も有料の証明書も不要で、<br>
  デバイスは必ず元のドライバーに戻ります。
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="#使い方">使い方</a> ·
  <a href="#セキュリティ">セキュリティ</a> ·
  <a href="#ビルドとテスト">ビルド</a> ·
  <a href="https://capitata.dev">capitata.dev</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/how-a-swap-works-dark.svg">
    <img src="docs/assets/how-a-swap-works.svg" alt="デバイスのドライバーを、通常のドライバーから WinUSB に変え、元に戻す。割り当ての変更では、デバイスをロックし、ジャーナルを書き、このハードウェア ID 用の INF とカタログを作り、署名してすぐに鍵を削除し、ステージングの間だけ証明書を信頼して、デバイスにインストールする。復元では、ドライバーストアからパッケージを削除し、デバイスインスタンスを削除すると、デバイスは通常のドライバーで戻る。残ったものは次の実行で元に戻す。" width="820">
  </picture><br>
  <sub>割り当ての変更と、元に戻す方法</sub>
</p>

winusb-swap は、Windows に組み込まれている WinUSB ドライバーを、1 つの USB デバイスインスタンスに、アプリが必要とする間だけ割り当て、そのあとデバイスを元のドライバーに戻す Rust のクレートと、小さな Windows のサービスです。

アプリがデバイスと直接通信できないドライバーを Windows が割り当てている場合に、winusb-swap が必要になります。たとえば、Windows は Android スマートフォンに MTP のドライバーを割り当てるため、アプリはスマートフォンを Android Open Accessory のモードに切り替えるベンダー要求を送れません。また、切り替えたあとのアクセサリーのデバイスにはドライバーがまったく割り当てられないため、アプリから開くこともできません。[aoa-link](https://github.com/Capitata-dev/aoa-link) は、この両方の手順で winusb-swap を使っています。

- **変更するのは 1 つのデバイスインスタンスだけです。** winusb-swap は、指定されたインスタンスのドライバーだけを変更し、ドライバーを置き換えたままにすることはありません。
- **変更の前に記録します。** winusb-swap は、何かを変更する前に、変更する内容を記録します。そのため、途中で中断された割り当ての変更も、あとでどのアプリから実行された winusb-swap でも元に戻せます。
- **複数のアプリが同時に使えます。** winusb-swap を使うアプリどうしが、デバイスを取り合うことはありません。
- **普段は管理者の確認が表示されません。** アプリのインストーラーが、必要なときだけ起動する小さなサービスを 1 回登録します。それ以降、アプリは管理者権限なしで割り当てを変更できます。
- **ドライバー本体も有料の証明書も不要です。** 生成する INF は、Windows 自身の `winusb.inf` を読み込むだけです。

## 割り当ての変更の仕組み

1. **ロック。** winusb-swap は、デバイスごとに PC 全体で 1 つのロックを取得します。ロックは、保護された作業フォルダーにあるロックファイル（`%ProgramData%\winusb-swap\locks\<ハッシュ>.lock`）を、共有なしで開いたものです。ロックを持つプロセスが終了すると、Windows がロックを解放します。
2. **ジャーナル。** 変更する内容を `%ProgramData%\winusb-swap\journal\<ハッシュ>.json` に記録します。
3. **INF。** このデバイスのハードウェア ID にだけ一致し、`Include = winusb.inf` と `Needs = WINUSB.NT` だけを含む INF と、そのカタログを生成します。
4. **署名。** 一時的な鍵と自己署名のコード署名証明書を作ってカタログに署名し、すぐに鍵を削除します。そのため、この鍵でほかのものに署名されることはありません。
5. **ステージング。** パッケージをドライバーストアにステージングする間だけ、証明書を LocalMachine の Root と TrustedPublisher のストアで信頼し、そのあと証明書を削除します。信頼している時間は 1〜2 秒です。
6. **インストール。** ステージングしたパッケージを、デバイスインスタンスにインストールします。

デバイスを元に戻すときは、winusb-swap がドライバーストアからパッケージを削除し、デバイスインスタンスを削除します。デバイスが再び現れると、Windows は通常のドライバーを選びます。割り当ての変更の途中でプロセスが終了した場合は、次にいずれかのアプリから winusb-swap が実行されたときに、ジャーナルをもとに変更を元に戻します。

設計の詳細は[設計メモ](docs/design.md)にあります。

## 動作の条件

- x64 の Windows で動作します。
- デバイスには USB のハードウェア ID が必要です。
- 割り当てを変更している間は、MTP でのファイルの読み書きなど、デバイスの通常の機能は使えません。

## 使い方

### 1. サービスを 1 回だけ、管理者権限でインストールする

アプリのインストーラーから、次のコマンドを実行してください。アプリ名（英数字、`-`、`_` からなる 40 文字以内）はアプリ独自のものにし、サービスを使ってよいプログラムを指定します。

```powershell
winusb-swap.exe install --app MyApp --allow "C:\Program Files\MyApp\MyApp.exe"
```

これで、`winusb-swap-MyApp` というサービスが登録されます。サービスはアプリが必要とするときに起動し、何もすることがない状態が 1 分続くと停止します。アプリは、標準ユーザーがプログラムを置き換えられない `Program Files` の下にインストールしてください。インストールの際には、サービスのプログラムと許可するプログラムの両方を確認し、標準ユーザーが置き換えられるものがあれば拒否します。

アンインストーラーからは、次のコマンドを実行してください。サービスを削除し、残っている割り当ての変更を元に戻します。

```powershell
winusb-swap.exe uninstall --app MyApp
```

### 2. アプリから、管理者権限なしで割り当てを変更する

```toml
[dependencies]
winusb-swap = { git = "https://github.com/Capitata-dev/winusb-swap" }
```

```rust
use winusb_swap::client;

// `swap` が存在する間、デバイスは WinUSB のまま。
let swap = client::swap_via_service("MyApp", r"USB\VID_18D1&PID_4EE1\0123456789ABCDEF")?;
let path = swap.path(); // WinUSB で開く。または nusb でデバイスを探す
// ... デバイスを使う ...
swap.restore()?;        // `swap` を破棄するだけでもよい。サービスとの接続を閉じても元に戻る
```

サービスは、次の条件をすべて満たす場合にだけ割り当てを変更します。

- 呼び出したプログラムが、`--allow` で登録したプログラムであること。
- デバイスが接続されていて、次のいずれかであること。MTP デバイス（`WUDFWpdMtp`）、ドライバーのないアクセサリーモードの Android スマートフォン（`VID_18D1&PID_2D00`〜`2D05`）、すでに WinUSB が割り当てられているデバイス。
- 同じデバイスの割り当てを、直前の 3 秒以内に変更していないこと。

アクセサリーモードに切り替わった直後の Android スマートフォンにはドライバーがないため、nusb などのライブラリの一覧にはまだ出てきません。次のように探してください。

```rust
let ids: Vec<String> = winusb_swap::android_accessories();
```

### サービスを使わない場合

すでに管理者権限で動いているプログラムは、デバイスの割り当てを直接変更できます。

```rust
let swap = winusb_swap::swap(instance_id, "MyApp")?;
let path = swap.wait_device_path(std::time::Duration::from_secs(15))?;
// ...
swap.restore()?;
```

### 残った変更の片付け

`winusb-swap.exe recover` を管理者権限で実行すると、デバイスを元に戻さずに終了したプロセスの割り当ての変更を元に戻します。サービスも、起動するたびに同じ処理を行います。

## セキュリティ

ドライバーのインストールには管理者権限が必要です。そのため、サービスは、登録されたプログラムからの限られた要求だけを受け付けるように作られています。

| 対策 | 内容 |
| --- | --- |
| 必要なときだけ起動 | サービスのスタートアップの種類は「手動」で、使われていないときは停止します。サービスを開始できるのは、対話的にログオンしているユーザーだけです。 |
| ローカルのパイプだけ | `\\.\pipe\winusb-swap-<アプリ名>` は、SYSTEM、Administrators、対話的にログオンしているユーザーからの接続だけを受け付け、ネットワークからの接続は拒否します。サービスはパイプを `FILE_FLAG_FIRST_PIPE_INSTANCE` で作るため、ほかのプログラムが先にその名前を取ることはできません。名前がすでに使われている場合、サービスは 30 秒間再試行します。 |
| 登録したプログラムだけ | 呼び出したプログラムの実行ファイルは、サービスのレジストリ値 `Parameters\AllowedClients` にあるパスと一致する必要があります。この値を変更できるのは管理者だけです。登録したときに署名があったプログラムは、同じ署名者の信頼できる署名が付いたままである必要があります。 |
| 限られた要求 | サービスが受け付ける要求は、「接続されているこのデバイスの割り当てを変更する」と「元に戻す」だけです。対象は上に挙げた種類のデバイスだけで、デバイスごとに回数を制限します。同時に受け付ける接続は 8 つまでで、最初の要求は 30 秒以内に届く必要があり、割り当ての変更を保つのは最長 24 時間です。拒否した要求と片付けの結果は、Windows のイベントログに記録します。 |
| 要求したユーザーだけが使える | 割り当てを変更している間、デバイスインターフェースを開けるのは SYSTEM、Administrators、要求したユーザーだけです。ほかのローカルのプロセスは開けません。 |
| 接続と連動 | アプリがパイプを閉じたり異常終了したりすると、サービスがデバイスを元に戻します。 |
| アプリ側もサービスを確認 | アプリ側は、パイプのサーバーのプロセスが、サービス コントロール マネージャーがそのサービスのものとして報告するプロセスである場合だけ接続を使います。サービスの再起動に備えて、接続したあとにもう一度問い合わせます。また、`SECURITY_IDENTIFICATION` で接続するため、サービスがアプリになりすますことはできません。 |
| 作業フォルダーの保護 | サービスは `%ProgramData%\winusb-swap` の権限を SYSTEM と Administrators だけに設定し直し、ほかの誰かが作ったフォルダーは別の場所に移します。ほかの誰かが書き込めるジャーナルや、想定外の場所を指すジャーナルは、名前に `.bad-…` を付けて別の場所に移し、そのデバイスのステージング済みのパッケージと作業フォルダーを片付けます。ドライバーストアから削除するのは、INF が `; Generated by winusb-swap` で始まるパッケージだけです。 |
| 短い時間だけの信頼 | 署名の鍵は署名の直後に削除し、証明書はステージングの間だけ信頼します。 |

## ほかのアプリとデバイスを共有するために

- ロックはデバイスごとのため、別々のデバイスなら同時に割り当てを変更できます。
- すべてのアプリが、ジャーナルを共通の 1 か所に保存します。そのため、どのアプリの winusb-swap でも、ほかのアプリが残した変更を片付けられます。
- パッケージ名にはアプリ名が含まれ（`winusb-swap-<アプリ名>-<ハッシュ>.inf`）、サービスもアプリごとに分かれています。そのため、あるアプリをアンインストールしても、ほかのアプリのサービスが削除されることはありません。
- すでに WinUSB を使っているデバイスは、ほかのアプリがインストールした可能性があるため、そのままにして、そのまま使います。
- winusb-swap は、USB ハブが登録する `GUID_DEVINTERFACE_USB_DEVICE` からデバイスを開きます。そのため、誰が WinUSB をインストールしたデバイスでも開けます。

## ビルドとテスト

```powershell
cargo build --release
cargo test
cargo clippy --all-targets
```

GitHub Actions は、すべてのプルリクエストで同じ確認を実行します。

`examples/aoa_start.rs` は、接続されている Android スマートフォンをアクセサリーモードに切り替えます。管理者権限で実行するか、`--service` を付けてインストール済みのサービスを介して実行します。`0123456789ABCDEF` は、デバイス マネージャーの「詳細」タブの「デバイス インスタンス パス」に表示される、スマートフォンのシリアル番号に置き換えてください。

```powershell
cargo run --example aoa_start -- "USB\VID_18D1&PID_4EE1\0123456789ABCDEF"
cargo run --example aoa_start -- "USB\VID_18D1&PID_4EE1\0123456789ABCDEF" MyApp --service
```

| パス | 内容 |
| --- | --- |
| `src/bin/winusb-swap.rs` | コマンドライン（`install`、`uninstall`、`recover`）と、サービスそのもの。 |
| `src/client.rs`、`src/protocol.rs` | サービスのアプリ側と、パイプでやり取りするメッセージ。 |
| `src/service.rs` | サービス。確認、接続ごとの割り当ての変更、片付け、イベントログ。 |
| `src/inf.rs`、`src/journal.rs` | 生成する INF とジャーナル。 |
| `src/win` | Windows の部分。デバイス、ロック、パイプ、署名、セキュリティの確認。 |
| `examples` | `aoa_start`。 |
| `docs` | [設計メモ](docs/design.md)。 |

## 脆弱性の報告

セキュリティ上の問題は、公開の Issue ではなく、GitHub の非公開の報告機能から報告してください：[脆弱性を報告する](https://github.com/Capitata-dev/winusb-swap/security/advisories/new)。

## ライセンス

winusb-swap は [Apache License 2.0](LICENSE) の下で公開しています。
winusb-swap は [Capitata](https://capitata.dev) が開発しています。

Copyright 2026 Capitata

<p align="center">
  <a href="https://capitata.dev">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/assets/capitata-dark.png">
      <img src="docs/assets/capitata-light.png" alt="Capitata" width="160">
    </picture>
  </a>
</p>
