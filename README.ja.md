<p align="center">
  <img src="assets/icon/robotou.png" width="128" alt="robotou のニンジンエンジニアロゴ">
</p>

# robotou

[English](README.md) | [简体中文](README.zh-CN.md) | 日本語

Rust で書かれた、コーディング・AI エージェント・SQL のためのターミナルワークスペース（TUI）です。

> 状態：初期段階。マイルストーン 1〜7、SQLite、設定エディターは実装済みです。残りの作業と検証については
> [ロードマップ](docs/roadmap.md)を参照してください。

## 現在できること

- ワークスペースのタブ、分割ペイン、ドックパネル、マウス操作、セッションの保存。
- 複数ファイルのエディター：シンタックスハイライト、検索／置換、システムクリップボード、LSP 連携。
- シェルのターミナルタブと Git パネル：ログ、差分、ステージ／ステージ解除、コミット、プッシュ。
- 複数プロバイダーの AI チャット、コンテキストのメンション、承認を経て実行される編集・コマンド・ネットワークツール。
- テキストブラウザー：ページタブ、履歴、フォーム、エージェント用の Web ツール（JavaScript は非対応）。
- SQLite ワークスペース：接続は既定で読み取り専用、SQL の編集、スキーマの閲覧、件数上限付きの結果表示。
- 2 段階認証コード（TOTP、HOTP、Steam）：暗号化された保管庫に保存され、その保管庫は Ente Auth のエクスポートとしても使えます。Ente の平文・暗号化エクスポートを読み込めます。
- IMAP と SMTP によるメール：複数アカウントを暗号化された保管庫に保存し、パスワードまたは Microsoft／Google でサインイン。閲覧、作成、返信、転送。
- 検証付きの設定エディター：保存／破棄の確認、外部での変更の検出。再起動で反映されます。

[使い方と設定](docs/usage.md)と[次の段階の仕様](docs/milestones/m6-sql-settings.md)も参照してください（文書は英語です）。

## ビルドと実行

```sh
cargo run            # デバッグビルド
cargo run --release  # 最適化ビルド
cargo run -- --fresh # 保存されたセッションを無視する（保存時は同じセッション名を使う）
cargo run -- --session work
cargo run -- ~/src/app  # フォルダーを、そのフォルダー専用のセッションで開く
```

引数なしで実行すると前回のワークスペースが開きます。Alt+O（または `≡` メニュー）で別のフォルダー、
ホスト、最近使ったワークスペースを開けます。Git の機能には PATH 上の `git` が必要で、言語サーバーは
別途インストールが必要です。エージェントのネットワークプロバイダーには、設定済みの認証情報が必要です。
SQLite は同梱されています。ソースからビルドするには Rust に加えて C ツールチェーンが必要です。

## ローカルでの確認

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

CI でもコンパイラーの警告はエラーとして扱われ、テストスイートは Linux と Windows の両方で実行されます。

受け入れテストは既定では無視されます。CI では Linux と Windows で実行されます。ローカルで実行するには、
PATH 上に `rust-analyzer`（`rustup component add rust-analyzer`）と `pyright-langserver`
（`npm install --global pyright`）が必要です：

```sh
cargo test -p robotou-lsp --test real_servers -- --ignored
cargo test -p robotou --test pty_smoke -- --ignored
```

実際のターミナルでのアプリの手動確認と、実際のプロバイダーに対するエージェントの確認（自分のキーが必要な、
無視されたテスト）については [docs/acceptance.md](docs/acceptance.md) を参照してください。

実際の SSH サーバーに対するリモートのテストには Docker が必要です。`ci/sshd/start.sh` は
`127.0.0.1:2201` と `:2202` に使い捨てのサーバーを 2 つ起動し、鍵を自分で作り、それらの SSH 設定を
書き出します。CI では Linux で実行されます：

```sh
mkdir -p /tmp/robotou-sshd && ci/sshd/start.sh /tmp/robotou-sshd
ROBOTOU_TEST_SSHD_CONFIG=/tmp/robotou-sshd/ssh_config \
  cargo test -p robotou-remote --test sshd -- --ignored
ci/sshd/stop.sh
```

SFTP クライアントとリモートバックエンドのテストは、ネットワークを使わず OpenSSH の `sftp-server` を直接
実行します：

```sh
ROBOTOU_TEST_SFTP_SERVER=/usr/lib/openssh/sftp-server \
  cargo test -p robotou-remote --test sftp -- --ignored
ROBOTOU_TEST_SFTP_SERVER=/usr/lib/openssh/sftp-server \
  cargo test -p robotou-remote --test remote_backend -- --ignored
```

## インストールと更新

Linux（x86_64、arm64）：`~/.local/bin` にインストールし、シェルの起動ファイル（`~/.zshrc`、
`~/.bashrc`、fish の `conf.d`、それ以外は `~/.profile`）に 1 行追加して PATH に入れます：

```sh
curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh
```

Windows（x86_64、PowerShell）：`%LOCALAPPDATA%\Programs\robotou` にインストールし、PATH に追加します：

```powershell
irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1 | iex
```

どちらも最新の `nightly` ビルドをインストールし、その前に SHA-256 を確認して shell 補完も
インストールします。`ROBOTOU_INSTALL_DIR` で別の場所にインストールでき、
`ROBOTOU_NO_MODIFY_PATH=1` で PATH、補完、起動ファイルには手を触れません。
`robotou update` も、自分のフォルダーが PATH にないときは同じ方法で追加します。その後は：

```sh
robotou update           # 最新のビルドをこのビルドに上書きインストール（次回起動から有効）
robotou update --check   # 新しいビルドがあるかどうかだけを表示
robotou completions install bash  # 指定した shell の補完をインストール
robotou --version        # robotou 0.1.0 (7248187)：ビルド元のコミット
```

インストールされた robotou は、起動時に 1 日 1 回新しいビルドを探し、あればステータスラインに表示します。
`config.toml` で `[update] auto = true` にするとインストールまで行い、`check = false` で探さなくなります。
自分でビルドしたもの（`cargo build`）は探さず、`robotou update` は `--force` を付けたときだけそれを置き換えます。

## リリース

CI を通った `main` へのコミットはそれぞれ、Linux（x86_64）と Windows（x86_64）向けに加え、システムの
libc に依存しない静的な Linux 向け（`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl`）に
ビルドされ、ローリングの [`nightly`](https://github.com/12Tall/robotou/releases/tag/nightly)
プレリリースとして、前のビルドを置き換えて公開されます。ダウンロードリンクは変わりません。例：

```sh
curl -L https://github.com/12Tall/robotou/releases/download/nightly/robotou-x86_64-unknown-linux-gnu.tar.gz | tar xz
./robotou-x86_64-unknown-linux-gnu/robotou
```

`v0.1.0` のようなタグをプッシュすると、バージョン付きのリリースになります。バイナリは同じもので、保持されます。
