// 从 OTA 包里提取分区镜像，供离线检查版本值用。
//
//   cargo run -p skyward-pack -- extract <os4.zip> <partition> [<partition>...]
//
// 每个分区写成 <partition>.img，打印它的大小和 SHA-256。boot 与 vendor
// 里的 AVB 属性和 build.prop 是密钥服务版本绑定的关键输入。

use anyhow::{Context, Result};
use std::path::PathBuf;

/// 从 OTA 包里提取分区镜像，供离线检查版本值用。
///
///   cargo run -p skyward-pack -- extract --package <os4.zip> boot vendor
///   cargo run -p skyward-pack -- extract --url <ota-url> boot vendor
///
/// 每个分区写成 <partition>.img，打印它的大小和 SHA-256。boot 与 vendor
/// 里的 AVB 属性和 build.prop 是密钥服务版本绑定的关键输入。`--url` 走
/// HTTP 按需取字节段，不必把整包下载下来。
#[derive(clap::Args)]
pub struct Extract {
    /// 含 payload.bin 的 OTA zip，或裸的 payload.bin。
    #[arg(long, conflicts_with = "url")]
    package: Option<PathBuf>,
    /// OTA 包的 HTTP 地址；只取需要的字节段。
    #[arg(long, conflicts_with = "package")]
    url: Option<String>,
    /// 要提取的分区名，如 boot、vendor。
    partitions: Vec<String>,
    /// 提出的镜像写到这个目录。
    #[arg(long, default_value = ".")]
    out: PathBuf,
}

pub fn run(args: Extract) -> Result<()> {
    let payload = match (&args.package, &args.url) {
        (Some(path), _) => unpayload::Payload::open(path)
            .with_context(|| format!("open {}", path.display()))?,
        (_, Some(url)) => unpayload::Payload::open_url(url)
            .with_context(|| format!("open {url}"))?,
        _ => anyhow::bail!("one of --package or --url is needed"),
    };;
    let options = unpayload::ExtractOptions {
        output_dir: args.out.clone(),
        partitions: args.partitions.clone(),
        ..Default::default()
    };
    let report = |event: unpayload::Event<'_>| match event {
        unpayload::Event::Started { partitions } => {
            for (name, bytes) in partitions {
                println!("taking {name} out of the package: {bytes} bytes");
            }
        }
        unpayload::Event::Extracted(image) => {
            println!("took {} out: {} bytes", image.partition, image.size)
        }
        unpayload::Event::Progress { .. } => {}
    };
    let taken = payload
        .extract(&options, &report)
        .with_context(|| "take the partitions out of the package")?;
    let said = |image: &unpayload::Extracted| {
        let sum = image
            .sha256
            .as_ref()
            .map(|b| b.iter().map(|x| format!("{x:02x}")).collect::<String>())
            .unwrap_or_else(|| "(none)".into());
        format!("wrote {} ({} bytes, sha256 {sum})", image.path.display(), image.size)
    };
    for image in &taken {
        println!("{}", said(image));
    }
    Ok(())
}
