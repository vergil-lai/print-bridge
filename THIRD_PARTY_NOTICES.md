# Third-Party Notices

This project includes or may distribute third-party components under their own
licenses.

## Native Office and HTML renderers

The native Office renderer uses [office2pdf](https://github.com/developer0hye/office2pdf)
0.12.1 and [Typst](https://github.com/typst/typst) under the [Apache License 2.0](LICENSE).
It shares the Chinese fonts below with the HTML renderer. Typst's default fonts
are disabled. The additional Noto Sans, Noto Serif and Selawik fallback fonts
from office2pdf are covered by the bundled SIL Open Font License 1.1.

The raw-html renderer uses [turbo-html2pdf-core](https://github.com/miaskiewicz/turbo-html2pdf)
and [turbo-dom](https://github.com/miaskiewicz/turbo-dom) under MIT.
It embeds Noto Sans SC Regular and Bold and Noto
Serif SC Regular from the [Noto CJK regional subsets](https://github.com/notofonts/noto-cjk/tree/f8d157532fbfaeda587e826d4cd5b21a49186f7c).
The [copyright notices, MIT license and SIL Open Font License 1.1](crates/runtime/assets/raw-html-licenses.txt)
ship with the desktop and server packages.

## PDFium for Windows x64

PrintBridge loads `pdfium.dll` in the Windows print worker. The installer
includes `pdfium-licenses.zip` next to the DLL. The archive contains the
binary distribution's LICENSE and complete licenses/ directory, including
the PDFium and third-party notices.

- [PDFium source](https://pdfium.googlesource.com/pdfium/+/refs/heads/chromium/8218)
- [Binaries and licenses](https://github.com/bblanchon/pdfium-binaries/releases/tag/chromium%2F8218)
- Build 161.0.8218.0 for Windows x64, without V8 or XFA
- `pdfium-win-x64.tgz` SHA-256 `b2618ee0062c49b784d42457f8ec9a7fa600f2068f3a3da29abed81966eae6ec`
- `bin/pdfium.dll` SHA-256 `11d98455fb929224ae006ee7ff4166acd8e251a76bd258938e8baf8a4458d710`
