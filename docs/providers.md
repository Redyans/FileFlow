# 云盘授权方式和可用范围

FileFlow 使用用户自己获得授权的应用和官方公开 API。程序不采集网盘密码，不使用 Cookie，也不调用第三方代授权服务。云盘服务商可能要求开发者身份认证、应用审核和接口权限审批。未拿到自己的应用凭证时，不能真实连接或验证账号。

## 百度网盘

首次连接使用百度网盘开放平台创建的个人应用名称、AppKey、SecretKey 及 OAuth 授权码。后续任务可复用本机已保存连接，同一应用下重新授权可沿用加密保存的 SecretKey。任务写入应用可访问的 `/apps/应用名称/` 范围。开放平台可能对账号、应用类型、调用额度、上传大小和权限设限。FileFlow 当前百度连接器已实现授权、目录浏览、多文件并行、分片上传下载、预览明细过滤和本地安全策略。大目录完整计划仍随文件数量占用内存。实际账号仍需用户自行授权测试。

百度网盘官方入口是[百度网盘开放平台](https://pan.baidu.com/union/doc/)。

## 阿里云盘个人盘

连接器依据阿里云盘 OpenAPI 和 OAuth 应用授权。用户需要在官方开发者门户创建或获批自己的应用并填写回调地址、Client ID 和 Client Secret。密钥与令牌存放于本机 DPAPI 保护的数据文件。

实现覆盖目录分页、列表、移动、分片上传、签名地址下载、令牌刷新和安全检查。用户需要先确认个人盘 OpenAPI 的当前准入资格与应用权限，FileFlow 没有内置共享凭证。尚未用真实授权账号进行线上端到端测试。

阿里云盘官方资料包括[开发者门户](https://www.alipan.com/developer)和[OpenAPI 文档](https://www.yuque.com/aliyundrive/zpfszx)。

## 115 网盘

115 开放平台公开 OAuth 2.0 授权码模式及 PKCE 设备扫码模式，并提供目录和文件 API。使用前需实名申请开发者入驻、创建并通过应用审核，使用自己的 AppID。频率限制与应用权限受平台管理。详情见 [115 官方核验记录](115.md)。

FileFlow 已实现 PKCE 扫码、令牌刷新、目录操作、分片上传和下载。使用者仍须取得自己的审核通过 AppID。当前没有获批应用和真实网盘账号可用于线上联调，不能视为真实账号验收完成。

115 官方入口是[115 生活开放平台](https://open.115.com/)。

## Microsoft OneDrive

使用 Microsoft Identity Platform 的 OAuth 2.0 委托授权和 Microsoft Graph。桌面程序应采用 Authorization Code + PKCE 与本地回调。个人、工作或学校账号以及世纪互联云的租户配置不同，用户可在连接时选择适用的云环境。当前发布的 rclone 后端包含 OneDrive 驱动，可以由用户授权已安装版本支持的功能。

OneDrive 参考资料包括[Microsoft Graph 用户授权](https://learn.microsoft.com/en-us/graph/auth-v2-user)和[rclone OneDrive](https://rclone.org/onedrive/)。

## Google Drive

使用 Google OAuth 桌面应用流程和 Drive API。第三方应用需配置自己的 Google Cloud 项目、桌面 OAuth 客户端和同意屏幕。测试状态项目可能限制可授权用户或令牌有效性，分发前需按 Google 要求配置发布状态。当前发布的 rclone 后端包含 Google Drive 驱动，支持性仍取决于用户自己应用和 API 配置。

Google Drive 参考资料包括[桌面应用 OAuth](https://developers.google.com/identity/protocols/oauth2/native-app)和[rclone Google Drive](https://rclone.org/drive/)。

## 夸克网盘

目前未核实到面向任意 Windows 桌面第三方应用的通用公开 OAuth 与文件 API。夸克提供官方客户端，也提供面向特定自动化场景的网盘 Skill 授权能力。该 Skill 的授权码只适用于其公布的 Skill 流程，不能据此声称 FileFlow 已能通用登录个人网盘。

可用做法是用夸克官方客户端把文件同步或下载至本地目录，再将该目录作为 FileFlow 的本地源或目标。只有夸克正式开放与本工具场景适用的 API 后，才可新增原生连接器。

官方入口：[夸克网盘](https://pan.quark.cn/)。

## 并发、速度和用户授权

云盘对并发、请求频率、单文件大小、下载链接有效期和带宽有各自限制。FileFlow 采用有界工作池并支持多文件并行。实际速度受本地磁盘、网络、账号套餐和服务端限制影响。用户应先在各平台官方页面完成自己的授权和申请，不要把账号密码、授权码、应用密钥或令牌发给他人。
