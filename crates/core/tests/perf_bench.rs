use geffeniuse_core::{content, download, instance, java, mods, mojang, packs, paths::Dirs, recent, screenshots, transfer, worlds};
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

fn tmp(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("gn-perf-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn make_png(w: u32, h: u32) -> Vec<u8> {
    let mut raw = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            raw.push(((x * 3 + y) & 0xff) as u8);
            raw.push(((x + y * 5) & 0xff) as u8);
            raw.push(((x ^ y) & 0xff) as u8);
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.write_header().unwrap().write_image_data(&raw).unwrap();
    }
    out
}

#[tokio::test]
#[ignore = "benchmark: prints timings"]
async fn bench_all_hotpaths() {
    let root = tmp("all");
    let dirs = Dirs::new(&root);
    dirs.ensure().await.unwrap();
    let client = reqwest::Client::new();

    // 1. Download prevalidation (4000 existing files)
    {
        let dir = root.join("dl4000");
        std::fs::create_dir_all(&dir).unwrap();
        let jobs: Vec<download::Job> = (0..4000)
            .map(|i| {
                let dest = dir.join(format!("f{i}.bin"));
                std::fs::write(&dest, [1u8; 64]).unwrap();
                download::Job {
                    url: "https://unreachable.invalid/x".into(),
                    dest,
                    sha1: Some("0".repeat(40)),
                    size: Some(64),
                }
            })
            .collect();
        let t = Instant::now();
        download::download_all(&client, jobs, 16, |_| {}).await.unwrap();
        println!("BENCH download_preval_4000: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
    }

    // 2. Warm launch prep: 4000 assets + 60 libs + 4 native jars (4MB total) + java
    {
        let mut objects = serde_json::Map::new();
        for i in 0..4000u32 {
            let hash = format!("{i:040x}");
            let sub = &hash[..2];
            let p = dirs.assets().join("objects").join(sub).join(&hash);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, [42u8; 32]).unwrap();
            objects.insert(format!("minecraft/sounds/s{i}.ogg"), serde_json::json!({ "hash": hash, "size": 32 }));
        }
        let idx_bytes = serde_json::to_vec(&serde_json::json!({ "objects": objects })).unwrap();
        let idx_path = dirs.assets().join("indexes/17.json");
        std::fs::create_dir_all(idx_path.parent().unwrap()).unwrap();
        std::fs::write(&idx_path, &idx_bytes).unwrap();

        let mut libs = Vec::new();
        for i in 0..60u32 {
            let rel = format!("org/example/lib{i}/1.0/lib{i}-1.0.jar");
            let dest = dirs.libraries().join(&rel);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            std::fs::write(&dest, [9u8; 1024]).unwrap();
            libs.push(mojang::Library {
                name: format!("org.example:lib{i}:1.0"),
                downloads: Some(mojang::LibDownloads {
                    artifact: Some(mojang::Artifact { path: Some(rel), url: "https://unreachable.invalid/lib.jar".into(), sha1: None, size: Some(1024) }),
                    classifiers: None,
                }),
                rules: vec![],
                natives: None,
                url: None,
            });
        }
        for i in 0..4u32 {
            let rel = format!("org/lwjgl/lwjgl-nat{i}/3.3/lwjgl-nat{i}-3.3-natives-linux.jar");
            let dest = dirs.libraries().join(&rel);
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&dest).unwrap());
            zw.start_file(format!("linux/x64/org/lwjgl/libnat{i}.so"), zip::write::SimpleFileOptions::default()).unwrap();
            let payload: Vec<u8> = (0..1_000_000usize).map(|k| ((k * 31 + i as usize) & 0xff) as u8).collect();
            zw.write_all(&payload).unwrap();
            zw.finish().unwrap();
            let sz = std::fs::metadata(&dest).unwrap().len();
            libs.push(mojang::Library {
                name: format!("org.lwjgl:lwjgl-nat{i}:3.3:natives-linux"),
                downloads: Some(mojang::LibDownloads {
                    artifact: Some(mojang::Artifact { path: Some(rel), url: "https://unreachable.invalid/nat.jar".into(), sha1: None, size: Some(sz) }),
                    classifiers: None,
                }),
                rules: vec![],
                natives: None,
                url: None,
            });
        }
        let client_jar = dirs.versions().join("1.21.1/1.21.1.jar");
        std::fs::create_dir_all(client_jar.parent().unwrap()).unwrap();
        std::fs::write(&client_jar, [7u8; 4096]).unwrap();

        let java_exe = if cfg!(windows) { "java.exe" } else { "java" };
        let java_bin = dirs.runtimes().join("java-runtime-delta/bin").join(java_exe);
        std::fs::create_dir_all(java_bin.parent().unwrap()).unwrap();
        std::fs::write(&java_bin, "#!/bin/sh\n").unwrap();
        std::fs::write(dirs.runtimes().join("java-runtime-delta/release"), "JAVA_VERSION=\"21.0.3\"\n").unwrap();

        let vj = mojang::VersionJson {
            id: "1.21.1".into(),
            main_class: "net.minecraft.client.main.Main".into(),
            libraries: libs,
            asset_index: Some(mojang::AssetIndexRef {
                id: "17".into(),
                url: "https://unreachable.invalid/17.json".into(),
                sha1: None,
                size: Some(idx_bytes.len() as u64),
            }),
            downloads: Some(mojang::Downloads {
                client: Some(mojang::Artifact { path: None, url: "https://unreachable.invalid/client.jar".into(), sha1: None, size: Some(4096) }),
            }),
            java_version: Some(mojang::JavaVersion { major_version: 21, component: Some("java-runtime-delta".into()) }),
            kind: "release".into(),
            ..Default::default()
        };
        let game_dir = root.join("warm_game");
        std::fs::create_dir_all(&game_dir).unwrap();
        let natives_dir = root.join("warm_natives");

        // Run #1 (populates natives)
        let t1 = Instant::now();
        let lf = mojang::install_version(&dirs, &client, &vj, &game_dir, 16, |_, _| {}).await.unwrap();
        let _ = tokio::fs::remove_dir_all(&natives_dir).await;
        mojang::extract_natives(&lf, &natives_dir).await.unwrap();
        let _ = java::find(21, None, &dirs.runtimes()).await.unwrap();
        println!("BENCH launch_prep_first: {:.2} ms", t1.elapsed().as_secs_f64() * 1000.0);

        // Run #2 (warm re-launch!)
        let t2 = Instant::now();
        let lf = mojang::install_version(&dirs, &client, &vj, &game_dir, 16, |_, _| {}).await.unwrap();
        mojang::extract_natives(&lf, &natives_dir).await.unwrap();
        let _ = java::find(21, None, &dirs.runtimes()).await.unwrap();
        println!("BENCH launch_prep_warm: {:.2} ms", t2.elapsed().as_secs_f64() * 1000.0);
    }

    // 3. Modpack ZIP extraction (600 override files, 2 prefixes, some overlapping)
    {
        let mrpack = root.join("big.mrpack");
        {
            let mut zw = zip::ZipWriter::new(std::fs::File::create(&mrpack).unwrap());
            zw.start_file("modrinth.index.json", zip::write::SimpleFileOptions::default()).unwrap();
            zw.write_all(br#"{"name":"BenchPack","files":[],"dependencies":{"minecraft":"1.21.1","fabric-loader":"0.16.5"}}"#).unwrap();
            let blob = vec![b'A'; 8192];
            for i in 0..500u32 {
                zw.start_file(format!("overrides/config/mod{}/cfg{i}.toml", i % 25), zip::write::SimpleFileOptions::default()).unwrap();
                zw.write_all(&blob).unwrap();
            }
            for i in 0..100u32 {
                zw.start_file(format!("client-overrides/config/mod{}/cfg{i}.toml", i % 25), zip::write::SimpleFileOptions::default()).unwrap();
                zw.write_all(&blob).unwrap();
            }
            zw.finish().unwrap();
        }
        let t = Instant::now();
        let inst = packs::import_mrpack(&dirs, &client, &mrpack, 16, packs::Cancel::default(), |_, _| {}).await.unwrap();
        println!("BENCH pack_import_600_overrides: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
        let _ = instance::delete(&dirs, &inst.id).await;
    }

    // 4. Screenshot thumbnails (8 x 1920x1080 PNGs: cold + 24 warm cache hits)
    {
        let inst = instance::create(&dirs, "Shots", "1.21.1", instance::Loader::Vanilla, None, None).await.unwrap();
        let sdir = instance::game_dir(&dirs, &inst.id).join("screenshots");
        std::fs::create_dir_all(&sdir).unwrap();
        let png_bytes = make_png(1920, 1080);
        for i in 0..8 {
            std::fs::write(sdir.join(format!("shot_{i}.png")), &png_bytes).unwrap();
        }
        let t_cold = Instant::now();
        let mut handles = Vec::new();
        for i in 0..8 {
            let d = dirs.clone();
            let id = inst.id.clone();
            handles.push(tokio::task::spawn_blocking(move || screenshots::thumbnail(&d, &id, &format!("shot_{i}.png")).unwrap()));
        }
        for h in handles {
            h.await.unwrap();
        }
        println!("BENCH thumbs_8x1080p_cold: {:.2} ms", t_cold.elapsed().as_secs_f64() * 1000.0);

        let t_warm = Instant::now();
        let mut handles = Vec::new();
        for i in 0..24 {
            let d = dirs.clone();
            let id = inst.id.clone();
            handles.push(tokio::task::spawn_blocking(move || screenshots::thumbnail(&d, &id, &format!("shot_{}.png", i % 8)).unwrap()));
        }
        for h in handles {
            h.await.unwrap();
        }
        println!("BENCH thumbs_24_warm_hits: {:.2} ms", t_warm.elapsed().as_secs_f64() * 1000.0);
        let _ = instance::delete(&dirs, &inst.id).await;
    }

    // 5. Instances + 300 mods + 30 packs + 150 worlds (list_content, instance::list, recent::list, worlds::list)
    {
        let mut ids = Vec::new();
        let icon_png = vec![0x89u8; 32 * 1024]; // 32KB fake icon.png per world
        for i in 0..15 {
            let inst = instance::create(&dirs, &format!("Pack {i}"), "1.21.1", instance::Loader::Fabric, Some("0.16.5".into()), None).await.unwrap();
            let g = instance::game_dir(&dirs, &inst.id);
            for w in 0..10 {
                let wd = g.join(format!("saves/World_{i}_{w}"));
                std::fs::create_dir_all(wd.join("region")).unwrap();
                std::fs::write(wd.join("level.dat"), [1u8; 16]).unwrap();
                std::fs::write(wd.join("icon.png"), &icon_png).unwrap();
                for r in 0..20 {
                    std::fs::write(wd.join(format!("region/r.{r}.0.mca")), [2u8; 128]).unwrap();
                }
            }
            ids.push(inst.id);
        }
        let main_id = &ids[0];
        let g = instance::game_dir(&dirs, main_id);
        std::fs::create_dir_all(g.join("mods")).unwrap();
        std::fs::create_dir_all(g.join("resourcepacks")).unwrap();
        std::fs::create_dir_all(g.join("shaderpacks")).unwrap();
        for i in 0..300 {
            std::fs::write(g.join(format!("mods/mod-{i:03}.jar")), [5u8; 256]).unwrap();
        }
        for i in 0..20 {
            std::fs::write(g.join(format!("resourcepacks/rp-{i:02}.zip")), [5u8; 256]).unwrap();
        }
        for i in 0..10 {
            std::fs::write(g.join(format!("shaderpacks/sh-{i:02}.zip")), [5u8; 256]).unwrap();
        }

        let t = Instant::now();
        let _ = instance::list(&dirs).await.unwrap();
        println!("BENCH instance_list_15: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        let _ = mods::list(&dirs, main_id).await.unwrap();
        let _ = content::list(&dirs, main_id).await.unwrap();
        println!("BENCH content_list_330: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        let _ = content::list_bundle(&dirs, main_id).await.unwrap();
        println!("BENCH content_bundle_330: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        let _ = recent::list(&dirs, 3).await.unwrap();
        println!("BENCH recent_list_150_worlds: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        let _ = worlds::list(&dirs).await.unwrap();
        println!("BENCH worlds_list_150_cold: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        let _ = worlds::list(&dirs).await.unwrap();
        println!("BENCH worlds_list_150_warm: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);

        // 6. Transfer duplicate + zip export
        let big = instance::create(&dirs, "BigExport", "1.21.1", instance::Loader::Vanilla, None, None).await.unwrap();
        let bg = instance::game_dir(&dirs, &big.id);
        std::fs::create_dir_all(bg.join("config")).unwrap();
        let txt = vec![b'x'; 32 * 1024];
        for i in 0..200 {
            std::fs::write(bg.join(format!("config/c{i}.json")), &txt).unwrap();
        }
        let t = Instant::now();
        let dup = transfer::duplicate(&dirs, &big.id).await.unwrap();
        println!("BENCH transfer_duplicate_200: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
        let _ = instance::delete(&dirs, &dup.id).await;

        let out_zip = root.join("backup.zip");
        let t = Instant::now();
        transfer::export(&dirs, &client, &big.id, transfer::Format::Zip, &out_zip).await.unwrap();
        println!("BENCH transfer_export_zip_200: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
    }

    // 7. SHA-1 hashing 100 x 1MB mod jars (sequential async baseline vs parallel)
    {
        let hdir = root.join("hash100");
        std::fs::create_dir_all(&hdir).unwrap();
        let payload: Vec<u8> = (0..1_000_000usize).map(|k| (k & 0xff) as u8).collect();
        let mut paths = Vec::new();
        for i in 0..100 {
            let p = hdir.join(format!("m{i}.jar"));
            std::fs::write(&p, &payload).unwrap();
            paths.push(p);
        }
        let t = Instant::now();
        let _ = download::sha1_files(paths.clone()).await;
        println!("BENCH sha1_100x1mb_par_cold: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        let _ = download::sha1_files(paths.clone()).await;
        println!("BENCH sha1_100x1mb_par_warm: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);

        let t = Instant::now();
        for p in &paths {
            let _ = download::sha1_file(p).await.unwrap();
        }
        println!("BENCH sha1_100x1mb_seq: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
    }

    let _ = std::fs::remove_dir_all(root);
}
