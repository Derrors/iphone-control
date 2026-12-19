# iphone-control 官方营销官网（机械蟹潮玩风 · 方案 01）

这是选定的 **10 套候选中的第 01 套「机械蟹 · 潮玩工业」** 深化而成的正式官网首页，
纯静态、无构建步骤、无外部 JS 依赖，可直接托管到任意静态服务器 / GitHub Pages。

- `index.html` —— 中文完整单页（内联 CSS/JS），含 SEO / Open Graph / JSON-LD / favicon
- `en/index.html` —— 英文完整单页（同一套设计与脚本，路径用 `../assets/`，canonical 指向 `/en/`）
- `assets/` —— 机械蟹品牌图、真机实拍、中/英文架构图、`og.jpg` / `og-en.jpg`（1200×630 分享图）
- `site.webmanifest` / `robots.txt` / `sitemap.xml`
- `serve.py` —— 本地预览（强制 `text/*; charset=utf-8`）：`python3 serve.py 8232`

中文页与英文页导航互加语言切换（`EN` / `中文`），并配 `hreflang` 交替链接。

## 本地预览

```bash
python3 serve.py 8232
# 打开 http://127.0.0.1:8232/
```

## 与现有 VitePress 文档站的衔接

现有文档站在 `website/`（VitePress，`base: '/iphone-control/'`），由
`.github/workflows/docs.yml` 构建到 `website/.vitepress/dist` 并部署到 Pages 根路径，
文档位于 `/guide/...`、`/en/...`。

推荐的整合方式（保持所有现有文档 URL 不变，只替换根首页 `/`）：

1. `docs.yml` 在 `pnpm run docs:build` 之后，把本目录的**首页与资源**覆盖进产物根：
   - `cp landing/index.html website/.vitepress/dist/index.html`
   - `cp -r landing/assets/. website/.vitepress/dist/assets/`
   - `cp landing/site.webmanifest website/.vitepress/dist/`
   - **不要**覆盖 `sitemap.xml` / `robots.txt`：VitePress 已生成含全部文档页的全量 sitemap
     和 `website/public/robots.txt`，其根 URL 即新首页，直接沿用即可。
2. 本页「使用文档 / 阅读完整文档」链接指向 `/guide/getting-started`（已修正）。
3. canonical / OG / JSON-LD 中的绝对地址默认 `https://derrors.github.io/iphone-control/`，
   与方案 A 的根部署一致；若改用自定义域名或子路径，全局替换该前缀（含 sitemap）。

> 备选 B：把 `landing/` 整体作为独立站点部署到 `/iphone-control/landing/` 或自定义域名，
> 此时需把 head 里的 canonical/og:url/og:image/twitter:image/JSON-LD url 与 `sitemap.xml`
> 改成子路径，并使用本目录自带的 robots/sitemap；文档站维持现状。

## 内容与事实

所有命令、版本（v0.5.2）、工具名、对比结论均与仓库 README / `landing-concepts/BRIEF.md` 一致，
未使用任何编造的 star / 用户数。品牌素材 `assets/crab*` 来自 `icon/Mechanical-Crab.zip`。
