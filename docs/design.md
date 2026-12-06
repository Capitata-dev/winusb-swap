# winusb-swap の設計

1 台の USB 機器だけに、少しのあいだ WinUSB を割り当て、用が済んだら元のドライバーに戻す部品。
最初の用途は、Android スマホに AOA（Android Open Accessory）の開始を頼むこと。
Windows は Android スマホに標準の MTP ドライバーを割り当てる。その上からは、アプリがベンダー要求を送れない。

## 守ること

- **ほかのソフトの邪魔をしない**。ドライバーを置き換えたままにしない。置き換えるのは、指定された機器のインスタンス 1 つだけ。
- **落ちても元に戻せる**。何を変えたかを先に記録し、記録にあるものだけを戻す。次に動いたとき（どのアプリからでも）続きを片付ける。
- **ほかのアプリが同じ部品を使っても競合しない**（下の「競合を避ける」）。

## 実機で確かめたこと（Windows 11、Pixel 7a、2026-12-06）

- **Windows 標準の winusb.inf を、ID の合わない機器に割り当てることはできない。**
  - `SetupDiBuildDriverInfoList`（クラスのドライバー一覧）には「WinUsb デバイス」が出る。機器のクラスを USBDevice に変えておく必要がある。
  - だが `DiInstallDevice` に渡しても、PnP サービスがハードウェア ID で選び直し、空のドライバー（NULL driver）が入る（setupapi.dev.log: `Installing NULL driver`）。driver store の winusb.inf を指しても同じ。
  - 古い経路の `SetupDiCallClassInstaller(DIF_INSTALLDEVICEFILES)` は `0xE000023E`（ERROR_DI_FUNCTION_OBSOLETE）で断られる。
- **機器のハードウェア ID に合う INF を自分で作り、その場で作った証明書で署名したカタログを付ければ入る**（libwdi と同じ考え方）。
  - 証明書を「信頼されたルート証明機関」と「信頼された発行元」に入れて `pnputil /add-driver /install` すると、警告なしで約 1.3 秒で切り替わる。
  - パッケージを `pnputil /delete-driver /uninstall` で消すと、機器は Windows 標準のドライバーに戻る。
- **機器のインスタンスを消す（`DiUninstallDevice`）と、次に現れたとき Windows が最適なドライバーを選び直す。** 機器がつながっていない（AOA に切り替わって消えた）インスタンスにも使える。

## 実装（Rust）で確かめたこと（2026-12-06）

`examples/aoa_start.rs` を管理者として実行した（Pixel 7a、充電のみ・ロック中）。

- 1.4 秒で WinUSB になり、AOA の版 2 を読み、開始の要求でスマホは `PID_2D00` になった。
- 戻したあと、証明書（Root / TrustedPublisher）、driver store のパッケージ、記録（journal）はどれも残っていない。
- 抜き差しすると、`PID_4EE1` は `wpdmtp.inf`（MTP）に戻った。
- 証明書は、パッケージを driver store に入れる（`SetupCopyOEMInfW`）あいだだけ信頼すれば足りる。そのあとの `DiInstallDevice` は、証明書を消したあとでも通った。

## 手順

1. **鍵を取る**: 機器のシリアル番号（なければインスタンス ID）ごとに、PC 全体の名前付きミューテックス `Global\winusb-swap-<ハッシュ>` を取る。取れなければ「ほかのアプリが使用中」で止める。
2. **記録を書く**: `%ProgramData%\winusb-swap\journal\<ハッシュ>.json` に、インスタンス ID、元のドライバー（INF 名）、これから入れるパッケージの名前、呼び出したアプリの名前を書く。
3. **INF とカタログを作る**: その機器のハードウェア ID だけに合う INF（中身は Windows 標準の WinUSB を `Include/Needs` で使うだけ）を一時フォルダに作る。カタログを作り、その場で作った証明書で署名する。**署名したらすぐ秘密鍵を消す**（ほかのものに署名できないように）。
4. **一瞬だけ信頼する**: 証明書を LocalMachine の Root と TrustedPublisher に入れ、`pnputil /add-driver /install` 相当（`DiInstallDriver` / `UpdateDriverForPlugAndPlayDevices`）を行い、**すぐに証明書を両方から消す**。信頼されている時間は数秒だけ。
5. **呼び出し元が使う**: WinUSB で開き、要求を送る（AOA なら 51 / 52 / 53）。
6. **戻す**: パッケージを driver store から消し、そのインスタンスを `DiUninstallDevice` で消す。次に現れたとき Windows が元のドライバーを選ぶ。記録を消し、鍵を放す。

途中で落ちたとき: 次に部品が動いたとき、記録が残っていれば 6 を行う（証明書が残っていれば消す）。インストーラーで入れるサービスも、起動時に同じ片付けをする。

## 競合を避ける

- **鍵は機器ごと**。別の機器なら同時に動ける。
- **記録と片付けは部品の共通の場所**（`%ProgramData%\winusb-swap`）。どのアプリが入れた部品でも、ほかのアプリの残したものを片付けられる。記録の形式に版を付ける。
- **パッケージの名前にアプリ名と目的を入れる**（`winusb-swap-<アプリ>-<ハッシュ>.inf`）。消すのは記録にある自分のものだけ。
- **すでに WinUSB が割り当てられている機器には、何もしない**（ほかのアプリが入れたものかもしれない）。そのまま開いて使う。
- **開くときは、自分のインターフェース GUID に頼らない**。WinUSB が付いていれば、USB ハブが登録する `GUID_DEVINTERFACE_USB_DEVICE` から開ける。だから、ほかのアプリが入れた WinUSB でも使える。

## 管理者権限

ドライバーを入れるには管理者権限が要る。アプリを毎回昇格させないために、インストール時にサービスを 1 つ入れる。
サービスは名前付きパイプで要求を受ける。受けるのは「このインスタンスを一時的に WinUSB に」「戻して」だけ。インスタンス ID は USB のものに限る。

## まだ決めていないこと

- 証明書と署名を Rust で書くか（`CertCreateSelfSignCertificate`、`CryptCATOpen` など。libwdi の `pki.c` は LGPL なので読まずに、Microsoft の資料から書く）。
- サービスへの要求を、どのアプリから受けてよいか（署名の確認など）。
