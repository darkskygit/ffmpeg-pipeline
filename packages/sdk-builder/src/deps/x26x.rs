use crate::utils;
use std::{fs, io, path::Path, process::Command};

pub fn build_x264(sources: &Path, output: &Path, jobs: usize, verbose: bool) -> io::Result<()> {
    let source = sources.join("x264");
    if !source.exists() {
        utils::clone_repository(
            "https://github.com/mirror/x264",
            &source,
            Some("stable"),
            Some("31e19f92f00c7003fa115047ce50978bc98c3a0d"),
            verbose,
        )?;
    }

    let args = [
        "--enable-static",
        "--enable-pic",
        "--disable-cli",
        "--disable-opencl",
    ];
    #[cfg(not(target_os = "windows"))]
    {
        let configured = Command::new("./configure")
            .current_dir(&source)
            .arg(format!("--prefix={}", output.display()))
            .args(args)
            .output();
        utils::handle_command_output(configured, "configure x264")?;
        utils::make_install(&source, jobs, "x264")?;
    }
    #[cfg(target_os = "windows")]
    {
        let script = format!(
            "cd '{}'\nCC=cl.exe ./configure --host=x86_64-w64-mingw32 --extra-cflags=-MT --prefix='{}' {}\nmake -j{jobs}\nmake install\n",
            utils::msys_path(&source), utils::msys_path(output), args.join(" "),
        );
        utils::run_msys_script(&output.join("_build/x264"), output, &script, "x264")?;
        fs::copy(output.join("lib/libx264.lib"), output.join("lib/x264.lib"))?;
    }
    Ok(())
}

pub fn build_x265(sources: &Path, output: &Path, jobs: usize, verbose: bool) -> io::Result<()> {
    let checkout = sources.join("x265-4.2");
    if !checkout.exists() {
        utils::clone_repository(
            "https://bitbucket.org/multicoreware/x265_git",
            &checkout,
            Some("4.2"),
            Some("e444744c03978c1fb4e037168967020cf2648427"),
            verbose,
        )?;
    }
    let source = checkout.join("source");
    let builds = output.join("_build/x265-4.2");
    let high_prefix = builds.join("high");
    let low_prefix = builds.join("low");
    let common = [
        "-DENABLE_SHARED=OFF",
        "-DENABLE_CLI=OFF",
        "-DENABLE_LIBNUMA=OFF",
        "-DENABLE_LIBVMAF=OFF",
        "-DSTATIC_LINK_CRT=ON",
        "-DENABLE_ASSEMBLY=ON",
    ]
    .map(str::to_string)
    .to_vec();
    let build = |name: &str, prefix: &Path, options: &[String]| {
        let dir = builds.join(name);
        let mut definitions = common.clone();
        definitions.extend_from_slice(options);
        #[cfg(not(target_os = "windows"))]
        return utils::run_cmake_install(&source, &dir, prefix, &definitions, jobs, name);
        #[cfg(target_os = "windows")]
        return utils::run_windows_cmake_install(
            &source,
            &dir,
            prefix,
            &definitions,
            "Release",
            jobs,
            name,
        );
    };

    let archive = if cfg!(target_os = "windows") {
        "x265-static.lib"
    } else {
        "libx265.a"
    };
    build(
        "x265-10bit",
        &high_prefix,
        &["-DHIGH_BIT_DEPTH=ON".into(), "-DEXPORT_C_API=OFF".into()],
    )?;
    let high = high_prefix.join("lib").join(archive);
    build(
        "x265-8bit",
        &low_prefix,
        &[
            "-DLINKED_10BIT=ON".into(),
            format!("-DEXTRA_LIB={}", high.display()),
        ],
    )?;
    let low = low_prefix.join("lib").join(archive);
    fs::create_dir_all(output.join("lib/pkgconfig"))?;
    fs::create_dir_all(output.join("include"))?;
    let combined = output.join("lib").join(if cfg!(target_os = "windows") {
        "x265.lib"
    } else {
        "libx265.a"
    });

    #[cfg(target_os = "windows")]
    let merge = Command::new("lib.exe")
        .arg("/NOLOGO")
        .arg(format!("/OUT:{}", combined.display()))
        .args([&low, &high])
        .output();
    #[cfg(target_os = "macos")]
    let merge = Command::new("libtool")
        .args(["-static", "-o"])
        .arg(&combined)
        .args([&low, &high])
        .output();
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let merge = Err(io::Error::other(
        "the x265 SDK recipe supports macOS and Windows",
    ));
    utils::handle_command_output(merge, "merge 8-bit and 10-bit x265")?;

    for header in ["x265.h", "x265_config.h"] {
        fs::copy(
            low_prefix.join("include").join(header),
            output.join("include").join(header),
        )?;
    }
    // CMake's .pc describes only the 8-bit build and can point at its build directory.
    let pc = fs::read_to_string(low_prefix.join("lib/pkgconfig/x265.pc"))?;
    let mut pc = pc
        .lines()
        .filter(|line| !line.starts_with("Libs.private:"))
        .map(|line| {
            if line.starts_with("prefix=") {
                "prefix=${pcfiledir}/../.."
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    pc.push_str(if cfg!(target_os = "windows") {
        "\nLibs.private: -llibcpmt\n"
    } else {
        "\nLibs.private: -lc++\n"
    });
    fs::write(output.join("lib/pkgconfig/x265.pc"), pc)?;
    Ok(())
}
