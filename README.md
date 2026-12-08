---
AIGC:
    Label: "1"
    ContentProducer: 001191440300708461136T1XGW3
    ProduceID: 7530ea31be2e175ebb5505a9e7a4ff65_11579996f2e711f1ba5f525400ffa3eb
    ReservedCode1: cT26aD+wgAhm6gfPUkEPyHqQZi9Ng73+h0dGej/iyJfT0G33h7l0t+sSy3IpP8wobcK7UuQ1t0YNDTE9drGD3kFtjdaBJJ7me1Q3b8Dl4x88r3RZy9s6Op5IXSz98y/7K7tPy22IruHRfenK9nBHQo02fQNG+gJtuyH879PQ/rQQN2iO6mjiC5F181o=
    ContentPropagator: 001191440300708461136T1XGW3
    PropagateID: 7530ea31be2e175ebb5505a9e7a4ff65_11579996f2e711f1ba5f525400ffa3eb
    ReservedCode2: cT26aD+wgAhm6gfPUkEPyHqQZi9Ng73+h0dGej/iyJfT0G33h7l0t+sSy3IpP8wobcK7UuQ1t0YNDTE9drGD3kFtjdaBJJ7me1Q3b8Dl4x88r3RZy9s6Op5IXSz98y/7K7tPy22IruHRfenK9nBHQo02fQNG+gJtuyH879PQ/rQQN2iO6mjiC5F181o=
---

# PHP Annotations for OpenIDEA

参考 PhpStorm 的 *PHP Annotations* 插件，为 OpenIDEA 提供 docblock 注解（annotation）与 PHP 8 Attribute 的编辑支持。

插件以 WASM 组件形式运行在 OpenIDEA 的 wasmtime / WASI preview2 沙箱中，声明 provider 贡献点，按需激活。

## 功能

| 能力 | provider | 行为 |
| --- | --- | --- |
| 注解补全 | `completion` | 在 docblock 内 `@` 之后补全项目中已声明的注解类（docblock 带 `@Annotation`／类带 `#[Attribute]`），显示 FQN、说明文档；未 import 时通过 `additional_edits` 自动补 `use` |
| 跳转定义 | `definition` | 光标落在注解名上，跳转到注解类声明（支持 `use` 别名解析） |
| 悬停文档 | `hover` | 显示注解的 FQN、所在文件与 docblock 摘要；无法解析时提示导入方式 |
| Import 快速修复 | `code-actions` | 注解未导入但可按命名空间解析时，提供 `Import annotation 'FQN'` |
| 未知注解提示 | `diagnostics` | docblock 内出现无法解析的注解时报 `unknown-annotation` 警告，跳过 `@param/@return/@var/@phpstan-*/@psalm-*` 等标准 PHPDoc 标签 |
| 重建索引 | command `reindex` | 清除注解索引缓存并重建，索引按项目根缓存 60 秒 |

与 PhpStorm 插件的差异：PhpStorm 版侧重注解命名空间注册 + `Optimize Imports`，本插件把注解类索引、补全、导航、诊断做成闭环，不依赖语言服务器（纯 Rust 静态解析，满足编辑路径 50ms 软时限）。

## 目录结构

```
php-annotations-openidea/
├── plugin.toml          # 清单：id/version/engines/wasm/activation/capabilities/contributes
├── Cargo.toml           # cdylib + rlib，release 走 opt-level="s" / lto / strip
├── src/
│   ├── lib.rs           # 插件入口、项目注解索引、各 provider 实现、reindex 命令
│   └── php.rs           # 轻量 PHP 解析：namespace / use / group use / alias / 类声明 / docblock 注解
├── sdk/openidea-plugin  # 随工程内嵌的官方 Rust SDK（含 wit 副本）
└── dist/plugin.wasm     # 构建产物，manifest 的 wasm 指向此文件
```

## 构建

```bash
source "$HOME/.cargo/env"
rustup target add wasm32-wasip2        # 只需一次
cargo test                             # 7 个解析单测
cargo build --release --target wasm32-wasip2
cp target/wasm32-wasip2/release/openidea_plugin_php_annotations.wasm dist/plugin.wasm
```

## 安装 / 本地调试

官方开发流程是 `openidea-plugin link`，等价于在 IDE 插件目录写 `links.json`：

```bash
# 等价于 openidea-plugin link <插件目录>
cat > "$HOME/Library/Application Support/ai.l0ng.openidea/plugins/links.json" <<'JSON'
{
  "paths": ["<本工程绝对路径>"]
}
JSON
```

随后在 OpenIDEA 中打开 `Settings › Plugins` 让宿主重新扫描（或重启应用）。插件会以链接（开发态）形式加载，不需要签名与版本目录。

卸载：把该路径从 `links.json` 的 `paths` 数组中删掉，再刷新插件列表。

## 权限

只申请 `project.read`（读取项目内文件以建立注解索引）。不访问网络、外部进程。

## 已知限制

- 索引上限 4000 个 `**/*.php` 文件，注解类数量受项目规模影响；大型仓库建议对 `vendor/` 之外的代码生效（当前仅跳过 `node_modules`）。
- 注解参数（`@Route("/x")` 中的表达式）不做校验，仅解析注解名。
- 类型名（`@var User` 里的 `User`）不属于本插件职责，交 PHP 语言能力处理。
