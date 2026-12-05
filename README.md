# Quireloft · 页间

页间是面向 Windows 和 Linux 的原生 Rust 文档阅读和编辑器。可以并排阅读 PDF、Office 文档、文本、图片和 CAD 图纸。文件解析在本机完成，Windows 应用无需 WebView2。

Quireloft is a native document reader and editor for Windows and Linux. It can display PDFs, Office documents, text, images, and CAD drawings side by side.

## 下载

在 [GitHub Releases](https://github.com/Autsunset/Quireloft-native/releases) 下载 Windows x64 安装包、Windows x64 便携包或 Linux x64 便携包。原生版会在后台查询稳定版本，下载并校验更新后可选择重启安装。

## 从源码构建

```sh
cargo build --manifest-path native/Cargo.toml --release --locked
```

构建、打包和发行说明见 [native/README.md](native/README.md)。

页间采用 [GNU GPL v3 或以后版本](LICENSE)。
