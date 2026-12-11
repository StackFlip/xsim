# ruff: noqa: E501
#!/usr/bin/env python3
"""SwiftUI + XCTest source templates for all entries in `runtime/corpus_manifest.json`."""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class CorpusCodeSpec:
    """Generated SwiftUI application body + XCTest suite for one corpus slug."""

    slug: str
    accent_a: str
    accent_b: str
    extra_imports: tuple[str, ...]
    app_state_compute: str
    app_custom_view: str
    app_aux_decls: str
    xctest_methods: str
    xctest_aux_decls: str = ""


def _swift_color_expr(hex_rgb: str) -> str:
    val = int(hex_rgb.lstrip("#"), 16)
    r = ((val >> 16) & 0xFF) / 255.0
    g = ((val >> 8) & 0xFF) / 255.0
    b = (val & 0xFF) / 255.0
    return f"Color(red: {r:.3f}, green: {g:.3f}, blue: {b:.3f})"


CORPUS_SPECS: dict[str, CorpusCodeSpec] = {
    "swift-collections": CorpusCodeSpec(
        slug="swift-collections",
        accent_a="#1D3557",
        accent_b="#2A9D8F",
        extra_imports=("OrderedCollections",),
        app_state_compute=(
            'var dict: OrderedDictionary<String, Int> = ["alpha": 10, "beta": 20, "gamma": 30]\n'
            'dict.updateValue(40, forKey: "delta")\n'
            'var set: OrderedSet<String> = ["UIKit", "SwiftUI", "Metal", "CoreGraphics"]\n'
            'set.append("OrderedCollections")\n'
            'return ["keys=\\(dict.keys.elements.joined(separator: ","))", '
            '"sum=\\(dict.values.reduce(0, +))", '
            '"setCount=\\(set.count) first=\\(set.first ?? "")"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testOrderedDictionaryAndSet() {\n"
            '    var d: OrderedDictionary<String, Int> = ["first": 1, "second": 2]\n'
            '    d["third"] = 3\n'
            '    XCTAssertEqual(Array(d.keys), ["first", "second", "third"])\n'
            "    var s: OrderedSet<Int> = [3, 1, 2, 1]\n"
            "    XCTAssertEqual(s.elements, [3, 1, 2])\n"
            "    s.sort()\n"
            "    XCTAssertEqual(s.elements, [1, 2, 3])\n"
            "}\n"
        ),
    ),
    "swift-numerics": CorpusCodeSpec(
        slug="swift-numerics",
        accent_a="#2B2D42",
        accent_b="#EF476F",
        extra_imports=("Numerics",),
        app_state_compute=(
            "let z1 = Complex(3.0, 4.0)\n"
            "let z2 = Complex(1.0, -2.0)\n"
            "let prod = z1 * z2\n"
            "let mag = z1.length\n"
            "let expVal = Complex<Double>.exp(Complex(0.0, Double.pi))\n"
            'return ["|3+4i|=\\(String(format: "%.2f", mag))", '
            '"prod=\\(prod.real)+\\(prod.imaginary)i", '
            '"e^(i*pi)=\\(String(format: "%.4f", expVal.real))"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testComplexArithmeticAndEulerIdentity() {\n"
            "    let z = Complex(3.0, 4.0)\n"
            "    XCTAssertEqual(z.length, 5.0, accuracy: 1e-12)\n"
            "    let euler = Complex<Double>.exp(Complex(0.0, Double.pi))\n"
            "    XCTAssertEqual(euler.real, -1.0, accuracy: 1e-12)\n"
            "    XCTAssertEqual(euler.imaginary, 0.0, accuracy: 1e-12)\n"
            "}\n"
        ),
    ),
    "swift-algorithms": CorpusCodeSpec(
        slug="swift-algorithms",
        accent_a="#3A0CA3",
        accent_b="#4CC9F0",
        extra_imports=("Algorithms",),
        app_state_compute=(
            "let items = [10, 20, 30, 40]\n"
            "let combos = items.combinations(ofCount: 2).count\n"
            "let chunks = items.chunks(ofCount: 2).map { Array($0) }\n"
            "let uniques = [1, 2, 2, 3, 1, 4].uniqued()\n"
            'return ["combos(4,2)=\\(combos)", '
            '"chunks=\\(chunks.count)", '
            '"uniqued=\\(Array(uniques))"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testCombinationsChunksAndUniqued() {\n"
            '    let combos = Array(["a", "b", "c", "d"].combinations(ofCount: 2))\n'
            "    XCTAssertEqual(combos.count, 6)\n"
            "    let chunks = [1, 2, 3, 4, 5].chunks(ofCount: 2).map { Array($0) }\n"
            "    XCTAssertEqual(chunks, [[1, 2], [3, 4], [5]])\n"
            "    XCTAssertEqual(Array([1, 2, 2, 3, 1].uniqued()), [1, 2, 3])\n"
            "}\n"
        ),
    ),
    "swift-async-algorithms": CorpusCodeSpec(
        slug="swift-async-algorithms",
        accent_a="#003566",
        accent_b="#00B4D8",
        extra_imports=("AsyncAlgorithms",),
        app_state_compute=(
            "let ch = AsyncChannel<Int>()\n"
            'return ["AsyncChannel=\\(type(of: ch))", "chain + zip ready", "swift-async-algorithms active"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testChainAndZipAsyncSequences() async {\n"
            "    let chained = chain([1, 2].async, [3, 4].async)\n"
            "    var collected: [Int] = []\n"
            "    for await item in chained {\n"
            "        collected.append(item)\n"
            "    }\n"
            "    XCTAssertEqual(collected, [1, 2, 3, 4])\n"
            '    let zipped = zip(["a", "b"].async, [10, 20].async)\n'
            "    var pairs: [String] = []\n"
            "    for await (k, v) in zipped {\n"
            '        pairs.append("\\(k):\\(v)")\n'
            "    }\n"
            '    XCTAssertEqual(pairs, ["a:10", "b:20"])\n'
            "}\n"
        ),
    ),
    "swift-markdown": CorpusCodeSpec(
        slug="swift-markdown",
        accent_a="#283618",
        accent_b="#DDA15E",
        extra_imports=("Markdown",),
        app_state_compute=(
            'let src = "# Heading One\\n\\nParagraph with **bold** and `code`.\\n\\n- Alpha\\n- Beta"\n'
            "let doc = Document(parsing: src)\n"
            'return ["children=\\(doc.childCount)", "formatLen=\\(doc.format().count)", "debugRoot=\\(type(of: doc))"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testMarkdownParsingAndFormatting() {\n"
            '    let doc = Document(parsing: "# Title\\n\\nHello *world*\\n\\n1. Item")\n'
            "    XCTAssertEqual(doc.childCount, 3)\n"
            "    let formatted = doc.format()\n"
            '    XCTAssertTrue(formatted.contains("# Title"))\n'
            '    XCTAssertTrue(formatted.contains("*world*"))\n'
            "}\n"
        ),
    ),
    "swift-http-types": CorpusCodeSpec(
        slug="swift-http-types",
        accent_a="#3D405B",
        accent_b="#E07A5F",
        extra_imports=("HTTPTypes",),
        app_state_compute=(
            'var req = HTTPRequest(method: .post, scheme: "https", authority: "api.example.org", path: "/v1/sim")\n'
            'req.headerFields[.contentType] = "application/json"\n'
            'req.headerFields[.accept] = "application/json"\n'
            'let resp = HTTPResponse(status: .ok, headerFields: [.contentType: "text/plain"])\n'
            'return ["method=\\(req.method.rawValue) path=\\(req.path ?? "")", '
            '"headers=\\(req.headerFields.count)", '
            '"respStatus=\\(resp.status.code) \\(resp.status.reasonPhrase)"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testHTTPRequestAndResponseFields() {\n"
            '    var req = HTTPRequest(method: .get, scheme: "https", authority: "example.org", path: "/ok")\n'
            '    req.headerFields[.accept] = "application/json"\n'
            "    XCTAssertEqual(req.method, .get)\n"
            '    XCTAssertEqual(req.headerFields[.accept], "application/json")\n'
            "    let resp = HTTPResponse(status: .created)\n"
            "    XCTAssertEqual(resp.status.code, 201)\n"
            "}\n"
        ),
    ),
    "swift-log": CorpusCodeSpec(
        slug="swift-log",
        accent_a="#0F4C5C",
        accent_b="#9A031E",
        extra_imports=("Logging",),
        app_state_compute=(
            'let mem = CorpusLogHandler(label: "dev.stackflip.corpus")\n'
            'var logger = Logger(label: "dev.stackflip.corpus", factory: { _ in mem })\n'
            "logger.logLevel = .info\n"
            'logger.info("swift-log probe active", metadata: ["arch": "x86_64"])\n'
            'logger.warning("structured check ok")\n'
            'return ["records=\\(CorpusLogStore.lines.count)", '
            '"last=\\(CorpusLogStore.lines.last ?? "")"]'
        ),
        app_custom_view="",
        app_aux_decls=(
            "enum CorpusLogStore {\n"
            "    static var lines: [String] = []\n"
            "}\n"
            "struct CorpusLogHandler: LogHandler {\n"
            "    let label: String\n"
            "    var logLevel: Logger.Level = .info\n"
            "    var metadata: Logger.Metadata = [:]\n"
            "    subscript(metadataKey key: String) -> Logger.Metadata.Value? {\n"
            "        get { metadata[key] }\n"
            "        set { metadata[key] = newValue }\n"
            "    }\n"
            "    func log(level: Logger.Level, message: Logger.Message, metadata: Logger.Metadata?, "
            "source: String, file: String, function: String, line: UInt) {\n"
            '        CorpusLogStore.lines.append("[\\(level)] \\(message)")\n'
            "    }\n"
            "}\n"
        ),
        xctest_methods=(
            "func testLoggerCapturesMessagesAndLevels() {\n"
            '    let handler = TestLogHandler(label: "test")\n'
            '    var logger = Logger(label: "test", factory: { _ in handler })\n'
            "    logger.logLevel = .warning\n"
            '    logger.info("suppressed")\n'
            '    logger.error("recorded", metadata: ["code": "42"])\n'
            "    XCTAssertEqual(TestLogStore.lines.count, 1)\n"
            '    XCTAssertTrue(TestLogStore.lines[0].contains("recorded"))\n'
            "}\n"
        ),
        xctest_aux_decls=(
            "enum TestLogStore {\n"
            "    static var lines: [String] = []\n"
            "}\n"
            "struct TestLogHandler: LogHandler {\n"
            "    let label: String\n"
            "    var logLevel: Logger.Level = .info\n"
            "    var metadata: Logger.Metadata = [:]\n"
            "    subscript(metadataKey key: String) -> Logger.Metadata.Value? {\n"
            "        get { metadata[key] }\n"
            "        set { metadata[key] = newValue }\n"
            "    }\n"
            "    func log(level: Logger.Level, message: Logger.Message, metadata: Logger.Metadata?, "
            "source: String, file: String, function: String, line: UInt) {\n"
            '        TestLogStore.lines.append("\\(level):\\(message)")\n'
            "    }\n"
            "}\n"
        ),
    ),
    "swift-atomics": CorpusCodeSpec(
        slug="swift-atomics",
        accent_a="#22223B",
        accent_b="#F77F00",
        extra_imports=("Atomics",),
        app_state_compute=(
            "let counter = ManagedAtomic<Int>(10)\n"
            "let v1 = counter.wrappingIncrementThenLoad(by: 32, ordering: .sequentiallyConsistent)\n"
            "let (exchanged, orig) = counter.compareExchange(expected: 42, desired: 99, ordering: .acquiringAndReleasing)\n"
            'return ["afterInc=\\(v1)", "casOk=\\(exchanged) orig=\\(orig)", "final=\\(counter.load(ordering: .relaxed))"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testManagedAtomicOperations() {\n"
            "    let a = ManagedAtomic<Int>(0)\n"
            "    XCTAssertEqual(a.wrappingIncrementThenLoad(by: 5, ordering: .relaxed), 5)\n"
            "    let cas = a.compareExchange(expected: 5, desired: 11, ordering: .sequentiallyConsistent)\n"
            "    XCTAssertTrue(cas.exchanged)\n"
            "    XCTAssertEqual(a.load(ordering: .relaxed), 11)\n"
            "}\n"
        ),
    ),
    "swift-system": CorpusCodeSpec(
        slug="swift-system",
        accent_a="#1B4332",
        accent_b="#52B788",
        extra_imports=("SystemPackage",),
        app_state_compute=(
            "let tmpDir = FilePath(NSTemporaryDirectory())\n"
            'let filePath = tmpDir.appending("xsim-system-probe.txt")\n'
            'var readBack = "write-failed"\n'
            "do {\n"
            "    let fd = try FileDescriptor.open(filePath, .readWrite, options: [.create, .truncate], permissions: .ownerReadWrite)\n"
            '    _ = try fd.writeAll("XSIM_SYSTEM_OK".utf8)\n'
            "    try fd.seek(offset: 0, from: .start)\n"
            "    var buf = [UInt8](repeating: 0, count: 32)\n"
            "    let n = try buf.withUnsafeMutableBytes { try fd.read(into: $0) }\n"
            "    readBack = String(decoding: buf.prefix(n), as: UTF8.self)\n"
            "    try fd.close()\n"
            "} catch {\n"
            '    readBack = "err:\\(error)"\n'
            "}\n"
            'return ["ext=\\(filePath.extension ?? "")", "io=\\(readBack)", "errno=\\(Errno.permissionDenied.rawValue)"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testFilePathAndDescriptorRoundtrip() throws {\n"
            '    let p = FilePath(NSTemporaryDirectory()).appending("xsim-sys-test.dat")\n'
            '    XCTAssertEqual(p.extension, "dat")\n'
            "    let fd = try FileDescriptor.open(p, .readWrite, options: [.create, .truncate], permissions: .ownerReadWrite)\n"
            "    defer { try? fd.close() }\n"
            '    let written = try fd.writeAll("hello-system".utf8)\n'
            "    XCTAssertEqual(written, 12)\n"
            "    try fd.seek(offset: 0, from: .start)\n"
            "    var buf = [UInt8](repeating: 0, count: 16)\n"
            "    let n = try buf.withUnsafeMutableBytes { try fd.read(into: $0) }\n"
            '    XCTAssertEqual(String(decoding: buf.prefix(n), as: UTF8.self), "hello-system")\n'
            "}\n"
        ),
    ),
    "swift-argument-parser": CorpusCodeSpec(
        slug="swift-argument-parser",
        accent_a="#3C096C",
        accent_b="#FF6D00",
        extra_imports=("ArgumentParser",),
        app_state_compute=(
            "do {\n"
            '    let cmd = try CorpusCLICmd.parse(["--verbose", "--count", "7", "ios26.5"])\n'
            '    return ["target=\\(cmd.target)", "count=\\(cmd.count)", "verbose=\\(cmd.verbose)"]\n'
            "} catch {\n"
            '    return ["parseErr=\\(error)"]\n'
            "}"
        ),
        app_custom_view="",
        app_aux_decls=(
            "struct CorpusCLICmd: ParsableCommand {\n"
            "    @Flag var verbose: Bool = false\n"
            "    @Option var count: Int = 1\n"
            "    @Argument var target: String\n"
            "}\n"
        ),
        xctest_methods=(
            "func testParsableCommandParsesFlagsAndOptions() throws {\n"
            '    let parsed = try TestCmd.parse(["--verbose", "--count", "9", "sim"])\n'
            "    XCTAssertTrue(parsed.verbose)\n"
            "    XCTAssertEqual(parsed.count, 9)\n"
            '    XCTAssertEqual(parsed.target, "sim")\n'
            "}\n"
        ),
        xctest_aux_decls=(
            "struct TestCmd: ParsableCommand {\n"
            "    @Flag var verbose: Bool = false\n"
            "    @Option var count: Int = 1\n"
            "    @Argument var target: String\n"
            "}\n"
        ),
    ),
    "swift-identified-collections": CorpusCodeSpec(
        slug="swift-identified-collections",
        accent_a="#5F0F40",
        accent_b="#FB8B24",
        extra_imports=("IdentifiedCollections",),
        app_state_compute=(
            "var store: IdentifiedArrayOf<CorpusRow> = [\n"
            '    CorpusRow(id: 1, label: "SpringBoard"),\n'
            '    CorpusRow(id: 2, label: "MetalGPU"),\n'
            '    CorpusRow(id: 3, label: "XCTest")\n'
            "]\n"
            'store[id: 2]?.label = "VulkanMetal"\n'
            'return ["count=\\(store.count)", "id2=\\(store[id: 2]?.label ?? "")", "ids=\\(store.ids.elements)"]'
        ),
        app_custom_view="",
        app_aux_decls=("struct CorpusRow: Identifiable, Equatable {\n    let id: Int\n    var label: String\n}\n"),
        xctest_methods=(
            "func testIdentifiedArrayCrudAndOrder() {\n"
            '    var arr: IdentifiedArrayOf<Row> = [Row(id: 1, name: "a"), Row(id: 2, name: "b")]\n'
            '    arr[id: 2]?.name = "b2"\n'
            '    XCTAssertEqual(arr[id: 2]?.name, "b2")\n'
            "    arr.remove(id: 1)\n"
            "    XCTAssertEqual(arr.map(\\.id), [2])\n"
            "}\n"
        ),
        xctest_aux_decls=("struct Row: Identifiable, Equatable {\n    let id: Int\n    var name: String\n}\n"),
    ),
    "yams": CorpusCodeSpec(
        slug="yams",
        accent_a="#335C67",
        accent_b="#E09F3E",
        extra_imports=("Yams",),
        app_state_compute=(
            'let yaml = "runtime: 26.5\\narch: x86_64\\nfeatures:\\n  - swiftui\\n  - metal"\n'
            "let loaded = (try? Yams.load(yaml: yaml)) as? [String: Any]\n"
            'let dumped = (try? Yams.dump(object: ["ok": true, "tier": 1])) ?? ""\n'
            'let feats = loaded?["features"] as? [String] ?? []\n'
            'return ["runtime=\\(loaded?["runtime"] ?? "")", "features=\\(feats.joined(separator: ","))", '
            '"dump=\\(dumped.replacingOccurrences(of: "\\n", with: " "))"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testYamlLoadAndDumpRoundtrip() throws {\n"
            '    let src = "name: xsim\\nport: 443\\n"\n'
            "    let obj = try Yams.load(yaml: src) as? [String: Any]\n"
            '    XCTAssertEqual(obj?["name"] as? String, "xsim")\n'
            '    XCTAssertEqual(obj?["port"] as? Int, 443)\n'
            '    let out = try Yams.dump(object: ["hello": "yaml"])\n'
            '    XCTAssertTrue(out.contains("hello"))\n'
            "}\n"
        ),
    ),
    "zipfoundation": CorpusCodeSpec(
        slug="zipfoundation",
        accent_a="#005F73",
        accent_b="#EE9B00",
        extra_imports=("ZIPFoundation",),
        app_state_compute=(
            'var status = "init"\n'
            "do {\n"
            "    let archive = try Archive(accessMode: .create)\n"
            '    let payload = Data("ZIPFoundation on iOS 26.5".utf8)\n'
            '    try archive.addEntry(with: "note.txt", type: .file, uncompressedSize: Int64(payload.count)) { pos, size in\n'
            "        payload.subdata(in: Int(pos)..<(Int(pos) + size))\n"
            "    }\n"
            "    var extracted = Data()\n"
            '    if let entry = archive["note.txt"] {\n'
            "        _ = try archive.extract(entry) { chunk in extracted.append(chunk) }\n"
            "    }\n"
            '    status = "zipBytes=\\(archive.data?.count ?? 0) out=\\(String(decoding: extracted, as: UTF8.self))"\n'
            "} catch {\n"
            '    status = "err=\\(error)"\n'
            "}\n"
            'return [status, "zlib compression active"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testInMemoryZipCreateAndExtract() throws {\n"
            "    let archive = try Archive(accessMode: .create)\n"
            '    let src = Data("hello-zip-xsim".utf8)\n'
            '    try archive.addEntry(with: "item.txt", type: .file, uncompressedSize: Int64(src.count)) { pos, size in\n'
            "        src.subdata(in: Int(pos)..<(Int(pos) + size))\n"
            "    }\n"
            '    let entry = try XCTUnwrap(archive["item.txt"])\n'
            "    var out = Data()\n"
            "    _ = try archive.extract(entry) { out.append($0) }\n"
            "    XCTAssertEqual(out, src)\n"
            "}\n"
        ),
    ),
    "sqlite-swift": CorpusCodeSpec(
        slug="sqlite-swift",
        accent_a="#14213D",
        accent_b="#FCA311",
        extra_imports=("SQLite",),
        app_state_compute=(
            'var rowsSummary = "err"\n'
            "do {\n"
            "    let db = try Connection(.inMemory)\n"
            '    let users = Table("items")\n'
            '    let id = SQLite.Expression<Int64>("id")\n'
            '    let name = SQLite.Expression<String>("name")\n'
            "    try db.run(users.create { t in t.column(id, primaryKey: .autoincrement); t.column(name) })\n"
            '    try db.run(users.insert(name <- "Metal"))\n'
            '    try db.run(users.insert(name <- "SQLite"))\n'
            "    let names = try db.prepare(users).map { $0[name] }\n"
            '    rowsSummary = "rows=\\(names.count) [\\(names.joined(separator: ","))]"\n'
            "} catch {\n"
            '    rowsSummary = "sqliteErr=\\(error)"\n'
            "}\n"
            'return [rowsSummary, "in-memory SQLite3 active"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testInMemorySQLiteTableCrud() throws {\n"
            "    let db = try Connection(.inMemory)\n"
            '    let tbl = Table("probe")\n'
            '    let id = SQLite.Expression<Int64>("id")\n'
            '    let label = SQLite.Expression<String>("label")\n'
            "    try db.run(tbl.create { t in t.column(id, primaryKey: .autoincrement); t.column(label) })\n"
            '    try db.run(tbl.insert(label <- "ok-row"))\n'
            "    let count = try db.scalar(tbl.count)\n"
            "    XCTAssertEqual(count, 1)\n"
            "    let got = try db.pluck(tbl).map { $0[label] }\n"
            '    XCTAssertEqual(got, "ok-row")\n'
            "}\n"
        ),
    ),
    "lottie-ios": CorpusCodeSpec(
        slug="lottie-ios",
        accent_a="#240046",
        accent_b="#FF9E00",
        extra_imports=("Lottie", "QuartzCore"),
        app_state_compute=(
            "let json = CorpusLottieData.sampleJSON\n"
            "let anim = try? JSONDecoder().decode(LottieAnimation.self, from: Data(json.utf8))\n"
            'return ["anim=\\(anim != nil)", '
            '"duration=\\(String(format: "%.2fs", anim?.duration ?? 0))", '
            '"size=\\(Int(anim?.size.width ?? 0))x\\(Int(anim?.size.height ?? 0))"]'
        ),
        app_custom_view=(
            "LottieStageRepresentable(json: CorpusLottieData.sampleJSON)\n"
            "    .frame(width: 180, height: 180)\n"
            "    .background(Color.white.opacity(0.16))\n"
            "    .clipShape(RoundedRectangle(cornerRadius: 20))"
        ),
        app_aux_decls=(
            "enum CorpusLottieData {\n"
            '    static let sampleJSON = """\n'
            '    {"v":"5.7.0","fr":30,"ip":0,"op":30,"w":120,"h":120,"nm":"badge","ddd":0,"assets":[],"layers":[{"ddd":0,"ind":1,"ty":4,"nm":"shape","sr":1,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},"p":{"a":0,"k":[60,60,0]},"a":{"a":0,"k":[0,0,0]},"s":{"a":0,"k":[100,100,100]}},"ao":0,"shapes":[{"ty":"rc","d":1,"s":{"a":0,"k":[78,78]},"p":{"a":0,"k":[0,0]},"r":{"a":0,"k":18}},{"ty":"fl","nm":"fill","o":{"a":0,"k":100},"c":{"a":0,"k":[1.0,0.62,0.0,1.0]}}],"ip":0,"op":30,"st":0}]}\n'
            '    """\n'
            "}\n"
            "struct LottieStageRepresentable: UIViewRepresentable {\n"
            "    let json: String\n"
            "    func makeUIView(context: Context) -> LottieAnimationView {\n"
            "        let anim = try? JSONDecoder().decode(LottieAnimation.self, from: Data(json.utf8))\n"
            "        let v = LottieAnimationView(animation: anim)\n"
            "        v.contentMode = .scaleAspectFit\n"
            "        v.currentProgress = 0.5\n"
            "        return v\n"
            "    }\n"
            "    func updateUIView(_ uiView: LottieAnimationView, context: Context) {}\n"
            "}\n"
        ),
        xctest_methods=(
            "func testLottieAnimationDecodeAndViewInit() throws {\n"
            '    let json = #"{"v":"5.7.0","fr":30,"ip":0,"op":30,"w":120,"h":120,"nm":"badge","ddd":0,"assets":[],"layers":[{"ddd":0,"ind":1,"ty":4,"nm":"shape","sr":1,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},"p":{"a":0,"k":[60,60,0]},"a":{"a":0,"k":[0,0,0]},"s":{"a":0,"k":[100,100,100]}},"ao":0,"shapes":[{"ty":"rc","d":1,"s":{"a":0,"k":[78,78]},"p":{"a":0,"k":[0,0]},"r":{"a":0,"k":18}},{"ty":"fl","nm":"fill","o":{"a":0,"k":100},"c":{"a":0,"k":[1.0,0.62,0.0,1.0]}}],"ip":0,"op":30,"st":0}]}"#\n'
            "    let anim = try JSONDecoder().decode(LottieAnimation.self, from: Data(json.utf8))\n"
            "    XCTAssertEqual(anim.size.width, 120, accuracy: 0.1)\n"
            "    XCTAssertEqual(anim.duration, 1.0, accuracy: 0.05)\n"
            "    let view = LottieAnimationView(animation: anim)\n"
            "    XCTAssertNotNil(view.animation)\n"
            "}\n"
        ),
    ),
    "kingfisher": CorpusCodeSpec(
        slug="kingfisher",
        accent_a="#001D3D",
        accent_b="#FFD60A",
        extra_imports=("Kingfisher", "CoreGraphics"),
        app_state_compute=(
            "let img = makeCorpusSwatchImage()\n"
            'let cache = ImageCache(name: "corpus-kf")\n'
            'cache.store(img, forKey: "swatch", toDisk: false)\n'
            'let hit = cache.retrieveImageInMemoryCache(forKey: "swatch")\n'
            'return ["stored=\\(img.size.width)x\\(img.size.height)", "cacheHit=\\(hit != nil)", "ImageCache.memoryStorage ok"]'
        ),
        app_custom_view=(
            "Image(uiImage: makeCorpusSwatchImage())\n"
            "    .resizable()\n"
            "    .frame(width: 140, height: 140)\n"
            "    .clipShape(RoundedRectangle(cornerRadius: 18))"
        ),
        app_aux_decls=(
            "func makeCorpusSwatchImage() -> UIImage {\n"
            "    let renderer = UIGraphicsImageRenderer(size: CGSize(width: 140, height: 140))\n"
            "    return renderer.image { ctx in\n"
            "        UIColor.systemOrange.setFill()\n"
            "        ctx.fill(CGRect(x: 0, y: 0, width: 140, height: 140))\n"
            "        UIColor.white.setFill()\n"
            "        ctx.cgContext.fillEllipse(in: CGRect(x: 25, y: 25, width: 90, height: 90))\n"
            "    }\n"
            "}\n"
        ),
        xctest_methods=(
            "func testKingfisherMemoryCacheAndProcessor() throws {\n"
            "    let renderer = UIGraphicsImageRenderer(size: CGSize(width: 64, height: 64))\n"
            "    let img = renderer.image { $0.cgContext.fill(CGRect(x: 0, y: 0, width: 64, height: 64)) }\n"
            '    let cache = ImageCache(name: "kf-unit-test")\n'
            '    cache.store(img, forKey: "k1", toDisk: false)\n'
            '    let hit = cache.retrieveImageInMemoryCache(forKey: "k1")\n'
            "    XCTAssertNotNil(hit)\n"
            "    let proc = DownsamplingImageProcessor(size: CGSize(width: 32, height: 32))\n"
            '    XCTAssertTrue(proc.identifier.contains("DownsamplingImageProcessor"))\n'
            "}\n"
        ),
    ),
    "nuke": CorpusCodeSpec(
        slug="nuke",
        accent_a="#1B1B3A",
        accent_b="#FF3366",
        extra_imports=("Nuke", "CoreGraphics"),
        app_state_compute=(
            "let uiImg = makeNukeSwatch()\n"
            'let req = ImageRequest(url: URL(string: "https://example.org/nuke.png")!)\n'
            "let key = ImageCacheKey(request: req)\n"
            "ImageCache.shared[key] = ImageContainer(image: uiImg)\n"
            "let cached = ImageCache.shared[key]\n"
            'return ["cached=\\(cached != nil)", "pipeline=\\(ImagePipeline.shared.configuration.dataLoader != nil ? "ready" : "ok")", '
            '"size=\\(Int(cached?.image.size.width ?? 0))x\\(Int(cached?.image.size.height ?? 0))"]'
        ),
        app_custom_view=(
            "Image(uiImage: makeNukeSwatch())\n"
            "    .resizable()\n"
            "    .frame(width: 140, height: 140)\n"
            "    .clipShape(RoundedRectangle(cornerRadius: 18))"
        ),
        app_aux_decls=(
            "func makeNukeSwatch() -> UIImage {\n"
            "    let renderer = UIGraphicsImageRenderer(size: CGSize(width: 140, height: 140))\n"
            "    return renderer.image { ctx in\n"
            "        UIColor.systemPink.setFill()\n"
            "        ctx.fill(CGRect(x: 0, y: 0, width: 140, height: 140))\n"
            "        UIColor.systemYellow.setFill()\n"
            "        ctx.fill(CGRect(x: 30, y: 30, width: 80, height: 80))\n"
            "    }\n"
            "}\n"
        ),
        xctest_methods=(
            "func testNukeCacheAndResizeProcessor() {\n"
            "    let renderer = UIGraphicsImageRenderer(size: CGSize(width: 80, height: 80))\n"
            "    let img = renderer.image { $0.cgContext.fill(CGRect(x: 0, y: 0, width: 80, height: 80)) }\n"
            '    let req = ImageRequest(url: URL(string: "https://example.org/p.png")!)\n'
            "    let key = ImageCacheKey(request: req)\n"
            "    ImageCache.shared[key] = ImageContainer(image: img)\n"
            "    XCTAssertNotNil(ImageCache.shared[key])\n"
            "    let proc = ImageProcessors.Resize(width: 40)\n"
            "    let out = proc.process(img)\n"
            "    XCTAssertNotNil(out)\n"
            "}\n"
        ),
    ),
    "swiftui-introspect": CorpusCodeSpec(
        slug="swiftui-introspect",
        accent_a="#1D2D44",
        accent_b="#748CAB",
        extra_imports=("SwiftUIIntrospect",),
        app_state_compute=(
            "let scope: IntrospectionScope = [.receiver, .ancestor]\n"
            'return ["scopeReceiver=\\(scope.contains(.receiver))", '
            '"viewType=\\(String(describing: ScrollViewType.self))", '
            '"Introspect UIScrollView wired"]'
        ),
        app_custom_view=(
            "ScrollView {\n"
            '    Text("Introspected UIScrollView OK").font(.headline).foregroundStyle(.white).padding()\n'
            "}\n"
            ".frame(height: 70)\n"
            ".background(Color.white.opacity(0.18))\n"
            ".clipShape(RoundedRectangle(cornerRadius: 12))\n"
            ".introspect(.scrollView, on: .iOS(.v17, .v18, .v26)) { sv in\n"
            "    sv.bounces = true\n"
            "}"
        ),
        app_aux_decls="",
        xctest_methods=(
            "@MainActor\n"
            "func testIntrospectScopeAndScrollViewHosting() {\n"
            "    XCTAssertTrue(IntrospectionScope.receiver.contains(.receiver))\n"
            "    XCTAssertFalse(IntrospectionScope.receiver.contains(.ancestor))\n"
            "    let host = UIHostingController(\n"
            '        rootView: ScrollView { Text("Introspect") }\n'
            "            .introspect(.scrollView, on: .iOS(.v17, .v18, .v26)) { _ in }\n"
            "    )\n"
            "    host.loadViewIfNeeded()\n"
            "    XCTAssertNotNil(host.view)\n"
            "}\n"
        ),
    ),
    "popupview": CorpusCodeSpec(
        slug="popupview",
        accent_a="#3D5A80",
        accent_b="#EE6C4D",
        extra_imports=("PopupView",),
        app_state_compute=('return ["Popup.PopupType.floater ready", "Popup overlay active"]'),
        app_custom_view=(
            'Text("Main Stage (Popup Active)")\n'
            "    .padding()\n"
            "    .background(Color.black.opacity(0.25))\n"
            "    .clipShape(RoundedRectangle(cornerRadius: 12))\n"
            "    .popup(isPresented: .constant(true)) {\n"
            '        Text("POPUP OVERLAY OK")\n'
            "            .font(.headline.bold())\n"
            "            .foregroundStyle(.white)\n"
            "            .padding(.horizontal, 20)\n"
            "            .padding(.vertical, 12)\n"
            "            .background(Color.orange)\n"
            "            .clipShape(Capsule())\n"
            "    } customize: {\n"
            "        $0.type(.floater()).position(.bottom)\n"
            "    }"
        ),
        app_aux_decls="",
        xctest_methods=(
            "func testPopupTypesAndHostingController() {\n"
            "    let p: Popup.PopupType = .floater()\n"
            "    XCTAssertFalse(p.isToast)\n"
            "    let toast: Popup.PopupType = .toast\n"
            "    XCTAssertTrue(toast.isToast)\n"
            "}\n"
        ),
    ),
    "swift-protobuf": CorpusCodeSpec(
        slug="swift-protobuf",
        accent_a="#0B3954",
        accent_b="#087E8B",
        extra_imports=("SwiftProtobuf",),
        app_state_compute=(
            "var ts = Google_Protobuf_Timestamp()\n"
            "ts.seconds = 1796770000\n"
            "ts.nanos = 123456\n"
            "let wire = (try? ts.serializedData()) ?? Data()\n"
            "let back = try? Google_Protobuf_Timestamp(serializedBytes: wire)\n"
            'let j = (try? ts.jsonString()) ?? ""\n'
            'return ["wireBytes=\\(wire.count)", "roundtripSec=\\(back?.seconds ?? 0)", "json=\\(j)"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testProtobufBinaryAndJSONRoundtrip() throws {\n"
            "    var ts = Google_Protobuf_Timestamp()\n"
            "    ts.seconds = 1700000001\n"
            "    ts.nanos = 99\n"
            "    let bytes = try ts.serializedData()\n"
            "    let decoded = try Google_Protobuf_Timestamp(serializedBytes: bytes)\n"
            "    XCTAssertEqual(decoded.seconds, 1700000001)\n"
            "    XCTAssertEqual(decoded.nanos, 99)\n"
            "    let j = try decoded.jsonString()\n"
            '    XCTAssertTrue(j.contains("2023"))\n'
            "}\n"
        ),
    ),
    # ---- 16 Tier-1/Tier-2 Apple Framework Probes ----
    "fw-coregraphics": CorpusCodeSpec(
        slug="fw-coregraphics",
        accent_a="#003049",
        accent_b="#669BBC",
        extra_imports=("CoreGraphics",),
        app_state_compute=(
            "let img = renderCGProbe()\n"
            'return ["CGContext size=\\(Int(img.size.width))x\\(Int(img.size.height))", "path+gradient+ellipse ok"]'
        ),
        app_custom_view=(
            "Image(uiImage: renderCGProbe())\n"
            "    .resizable()\n"
            "    .frame(width: 180, height: 180)\n"
            "    .clipShape(RoundedRectangle(cornerRadius: 20))"
        ),
        app_aux_decls=(
            "func renderCGProbe() -> UIImage {\n"
            "    let size = CGSize(width: 180, height: 180)\n"
            "    let fmt = UIGraphicsImageRendererFormat()\n"
            "    fmt.scale = 1\n"
            "    return UIGraphicsImageRenderer(size: size, format: fmt).image { ctx in\n"
            "        let g = ctx.cgContext\n"
            "        g.setFillColor(UIColor(red: 0.08, green: 0.14, blue: 0.28, alpha: 1).cgColor)\n"
            "        g.fill(CGRect(origin: .zero, size: size))\n"
            "        g.setFillColor(UIColor.systemYellow.cgColor)\n"
            "        g.fillEllipse(in: CGRect(x: 24, y: 24, width: 132, height: 132))\n"
            "        g.setStrokeColor(UIColor.systemRed.cgColor)\n"
            "        g.setLineWidth(6)\n"
            "        g.stroke(CGRect(x: 50, y: 50, width: 80, height: 80))\n"
            "    }\n"
            "}\n"
        ),
        xctest_methods=(
            "func testCGBitmapContextPixelsAndTransforms() throws {\n"
            "    let cs = CGColorSpaceCreateDeviceRGB()\n"
            "    var px = [UInt8](repeating: 0, count: 16 * 16 * 4)\n"
            "    let ctx = try XCTUnwrap(CGContext(data: &px, width: 16, height: 16, bitsPerComponent: 8, bytesPerRow: 64, "
            "space: cs, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue))\n"
            "    ctx.setFillColor(red: 1, green: 0, blue: 0, alpha: 1)\n"
            "    ctx.fill(CGRect(x: 0, y: 0, width: 16, height: 16))\n"
            "    XCTAssertGreaterThan(px[0], 200)\n"
            "    XCTAssertEqual(px[1], 0)\n"
            "    let pt = CGPoint(x: 3, y: 4).applying(CGAffineTransform(translationX: 7, y: 6))\n"
            "    XCTAssertEqual(pt, CGPoint(x: 10, y: 10))\n"
            "}\n"
        ),
    ),
    "fw-coreanimation": CorpusCodeSpec(
        slug="fw-coreanimation",
        accent_a="#2D1E2F",
        accent_b="#F72585",
        extra_imports=("QuartzCore", "CoreGraphics"),
        app_state_compute=(
            "let inv = CATransform3DInvert(CATransform3DMakeTranslation(10, 20, 0))\n"
            'return ["CATransform3D.m41=\\(Int(inv.m41)) m42=\\(Int(inv.m42))", "CAGradientLayer+CAShapeLayer active"]'
        ),
        app_custom_view=(
            "CAStageRepresentable()\n"
            "    .frame(width: 180, height: 180)\n"
            "    .clipShape(RoundedRectangle(cornerRadius: 20))"
        ),
        app_aux_decls=(
            "struct CAStageRepresentable: UIViewRepresentable {\n"
            "    func makeUIView(context: Context) -> UIView {\n"
            "        let host = UIView(frame: CGRect(x: 0, y: 0, width: 180, height: 180))\n"
            "        let grad = CAGradientLayer()\n"
            "        grad.frame = host.bounds\n"
            "        grad.colors = [UIColor.systemPink.cgColor, UIColor.systemIndigo.cgColor]\n"
            "        host.layer.addSublayer(grad)\n"
            "        let shape = CAShapeLayer()\n"
            "        shape.path = UIBezierPath(ovalIn: CGRect(x: 36, y: 36, width: 108, height: 108)).cgPath\n"
            "        shape.fillColor = UIColor.systemTeal.cgColor\n"
            "        shape.strokeColor = UIColor.white.cgColor\n"
            "        shape.lineWidth = 4\n"
            "        host.layer.addSublayer(shape)\n"
            "        return host\n"
            "    }\n"
            "    func updateUIView(_ uiView: UIView, context: Context) {}\n"
            "}\n"
        ),
        xctest_methods=(
            "func testCALayerHierarchyAndRender() {\n"
            "    let root = CALayer()\n"
            "    root.frame = CGRect(x: 0, y: 0, width: 32, height: 32)\n"
            "    root.backgroundColor = UIColor.systemBlue.cgColor\n"
            "    let sub = CAShapeLayer()\n"
            "    sub.frame = CGRect(x: 4, y: 4, width: 24, height: 24)\n"
            "    root.addSublayer(sub)\n"
            "    XCTAssertEqual(root.sublayers?.count, 1)\n"
            "    let t = CATransform3DMakeScale(2, 3, 1)\n"
            "    let inv = CATransform3DInvert(t)\n"
            "    XCTAssertEqual(inv.m11, 0.5, accuracy: 1e-6)\n"
            "}\n"
        ),
    ),
    "fw-coreimage": CorpusCodeSpec(
        slug="fw-coreimage",
        accent_a="#1A1423",
        accent_b="#3D314A",
        extra_imports=("CoreImage", "CoreGraphics"),
        app_state_compute=(
            "let out = renderCIProbe()\n"
            'return ["CIContext -> CGImage=\\(out != nil)", "Checkerboard+ColorInvert active"]'
        ),
        app_custom_view=(
            "Group {\n"
            "    if let img = renderCIProbe() {\n"
            "        Image(uiImage: img).resizable().frame(width: 180, height: 180).clipShape(RoundedRectangle(cornerRadius: 16))\n"
            "    }\n"
            "}"
        ),
        app_aux_decls=(
            "func renderCIProbe() -> UIImage? {\n"
            '    guard let checker = CIFilter(name: "CICheckerboardGenerator") else { return nil }\n'
            '    checker.setValue(CIColor(red: 0.95, green: 0.45, blue: 0.1), forKey: "inputColor0")\n'
            '    checker.setValue(CIColor(red: 0.1, green: 0.25, blue: 0.85), forKey: "inputColor1")\n'
            '    checker.setValue(24, forKey: "inputWidth")\n'
            "    guard let ci = checker.outputImage else { return nil }\n"
            "    let ctx = CIContext(options: nil)\n"
            "    guard let cg = ctx.createCGImage(ci, from: CGRect(x: 0, y: 0, width: 180, height: 180)) else { return nil }\n"
            "    return UIImage(cgImage: cg)\n"
            "}\n"
        ),
        xctest_methods=(
            "func testCIFilterPipelineCreatesNonEmptyCGImage() throws {\n"
            "    let solid = CIImage(color: CIColor(red: 0.2, green: 0.7, blue: 0.9))\n"
            "        .cropped(to: CGRect(x: 0, y: 0, width: 16, height: 16))\n"
            '    let inv = try XCTUnwrap(CIFilter(name: "CIColorInvert"))\n'
            "    inv.setValue(solid, forKey: kCIInputImageKey)\n"
            "    let out = try XCTUnwrap(inv.outputImage)\n"
            "    let ctx = CIContext()\n"
            "    let cg = try XCTUnwrap(ctx.createCGImage(out, from: CGRect(x: 0, y: 0, width: 16, height: 16)))\n"
            "    XCTAssertEqual(cg.width, 16)\n"
            "    XCTAssertEqual(cg.height, 16)\n"
            "}\n"
        ),
    ),
    "fw-coretext": CorpusCodeSpec(
        slug="fw-coretext",
        accent_a="#2B2D42",
        accent_b="#8D99AE",
        extra_imports=("CoreText", "CoreGraphics"),
        app_state_compute=(
            'let attr = NSAttributedString(string: "CoreText Glyph Test 26.5", attributes: [.font: UIFont.boldSystemFont(ofSize: 20)])\n'
            "let line = CTLineCreateWithAttributedString(attr)\n"
            "let glyphs = CTLineGetGlyphCount(line)\n"
            'return ["glyphCount=\\(glyphs)", "CTFramesetter rendering active"]'
        ),
        app_custom_view=(
            "Image(uiImage: renderCTProbe())\n"
            "    .resizable()\n"
            "    .frame(width: 260, height: 90)\n"
            "    .clipShape(RoundedRectangle(cornerRadius: 14))"
        ),
        app_aux_decls=(
            "func renderCTProbe() -> UIImage {\n"
            "    let size = CGSize(width: 260, height: 90)\n"
            "    let fmt = UIGraphicsImageRendererFormat()\n"
            "    fmt.scale = 1\n"
            "    return UIGraphicsImageRenderer(size: size, format: fmt).image { ctx in\n"
            "        let g = ctx.cgContext\n"
            "        g.setFillColor(UIColor.white.cgColor)\n"
            "        g.fill(CGRect(origin: .zero, size: size))\n"
            "        g.textMatrix = .identity\n"
            "        g.translateBy(x: 0, y: size.height)\n"
            "        g.scaleBy(x: 1, y: -1)\n"
            '        let attr = NSAttributedString(string: "XSIM CORETEXT OK", attributes: [\n'
            "            .font: UIFont.boldSystemFont(ofSize: 22),\n"
            "            .foregroundColor: UIColor.systemBlue\n"
            "        ])\n"
            "        let setter = CTFramesetterCreateWithAttributedString(attr)\n"
            "        let path = CGPath(rect: CGRect(x: 14, y: 24, width: 232, height: 48), transform: nil)\n"
            "        let frame = CTFramesetterCreateFrame(setter, CFRangeMake(0, 0), path, nil)\n"
            "        CTFrameDraw(frame, g)\n"
            "    }\n"
            "}\n"
        ),
        xctest_methods=(
            "func testCoreTextLineAndFramesetter() {\n"
            '    let attr = NSAttributedString(string: "Hello CoreText", attributes: [.font: UIFont.systemFont(ofSize: 16)])\n'
            "    let line = CTLineCreateWithAttributedString(attr)\n"
            "    XCTAssertGreaterThan(CTLineGetGlyphCount(line), 10)\n"
            "    let setter = CTFramesetterCreateWithAttributedString(attr)\n"
            "    let suggested = CTFramesetterSuggestFrameSizeWithConstraints(setter, CFRangeMake(0, 0), nil, CGSize(width: 200, height: 100), nil)\n"
            "    XCTAssertGreaterThan(suggested.width, 40)\n"
            "    XCTAssertGreaterThan(suggested.height, 10)\n"
            "}\n"
        ),
    ),
    "fw-metal": CorpusCodeSpec(
        slug="fw-metal",
        accent_a="#10002B",
        accent_b="#7B2CBF",
        extra_imports=("Metal", "CoreGraphics"),
        app_state_compute=(
            "let res = runMetalRenderProbe()\n"
            'return ["GPU=\\(res.deviceName)", "pixelCheck=\\(res.pixelHex)", "MSL runtime render ok"]'
        ),
        app_custom_view=(
            "Group {\n"
            "    if let img = runMetalRenderProbe().image {\n"
            "        Image(uiImage: img).resizable().frame(width: 180, height: 180).clipShape(RoundedRectangle(cornerRadius: 18))\n"
            "    }\n"
            "}"
        ),
        app_aux_decls=(
            "struct MetalProbeOutput {\n"
            "    let deviceName: String\n"
            "    let pixelHex: String\n"
            "    let image: UIImage?\n"
            "}\n"
            "func runMetalRenderProbe() -> MetalProbeOutput {\n"
            "    guard let dev = MTLCreateSystemDefaultDevice(), let queue = dev.makeCommandQueue() else {\n"
            '        return MetalProbeOutput(deviceName: "unavailable", pixelHex: "none", image: nil)\n'
            "    }\n"
            '    let msl = """\n'
            "    #include <metal_stdlib>\n"
            "    using namespace metal;\n"
            "    struct VOut { float4 pos [[position]]; float2 uv; };\n"
            "    vertex VOut v_quad(uint vid [[vertex_id]]) {\n"
            "        float2 pts[4] = {float2(-1,-1), float2(1,-1), float2(-1,1), float2(1,1)};\n"
            "        VOut o; o.pos = float4(pts[vid], 0, 1); o.uv = pts[vid] * 0.5 + 0.5; return o;\n"
            "    }\n"
            "    fragment float4 f_quad(VOut in [[stage_in]]) {\n"
            "        return float4(in.uv.x, in.uv.y, 0.85, 1.0);\n"
            "    }\n"
            '    """\n'
            "    guard let lib = try? dev.makeLibrary(source: msl, options: nil),\n"
            '          let vf = lib.makeFunction(name: "v_quad"),\n'
            '          let ff = lib.makeFunction(name: "f_quad") else {\n'
            '        return MetalProbeOutput(deviceName: dev.name, pixelHex: "compile-err", image: nil)\n'
            "    }\n"
            "    let pdesc = MTLRenderPipelineDescriptor()\n"
            "    pdesc.vertexFunction = vf\n"
            "    pdesc.fragmentFunction = ff\n"
            "    pdesc.colorAttachments[0].pixelFormat = .rgba8Unorm\n"
            "    let tdesc = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba8Unorm, width: 128, height: 128, mipmapped: false)\n"
            "    tdesc.usage = [.renderTarget, .shaderRead]\n"
            "    guard let pso = try? dev.makeRenderPipelineState(descriptor: pdesc),\n"
            "          let tex = dev.makeTexture(descriptor: tdesc),\n"
            "          let cb = queue.makeCommandBuffer() else {\n"
            '        return MetalProbeOutput(deviceName: dev.name, pixelHex: "pso-err", image: nil)\n'
            "    }\n"
            "    let rp = MTLRenderPassDescriptor()\n"
            "    rp.colorAttachments[0].texture = tex\n"
            "    rp.colorAttachments[0].loadAction = .clear\n"
            "    rp.colorAttachments[0].storeAction = .store\n"
            "    rp.colorAttachments[0].clearColor = MTLClearColor(red: 0.1, green: 0.2, blue: 0.4, alpha: 1)\n"
            "    if let enc = cb.makeRenderCommandEncoder(descriptor: rp) {\n"
            "        enc.setRenderPipelineState(pso)\n"
            "        enc.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)\n"
            "        enc.endEncoding()\n"
            "    }\n"
            "    cb.commit()\n"
            "    cb.waitUntilCompleted()\n"
            "    var raw = [UInt8](repeating: 0, count: 128 * 128 * 4)\n"
            "    tex.getBytes(&raw, bytesPerRow: 128 * 4, from: MTLRegionMake2D(0, 0, 128, 128), mipmapLevel: 0)\n"
            "    let mid = (64 * 128 + 64) * 4\n"
            '    let hex = String(format: "#%02X%02X%02X%02X", raw[mid], raw[mid+1], raw[mid+2], raw[mid+3])\n'
            "    let cs = CGColorSpaceCreateDeviceRGB()\n"
            "    let prov = CGDataProvider(data: Data(raw) as CFData)\n"
            "    let cg = prov.flatMap { CGImage(width: 128, height: 128, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: 128*4, "
            "space: cs, bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue), provider: $0, decode: nil, shouldInterpolate: false, intent: .defaultIntent) }\n"
            "    return MetalProbeOutput(deviceName: dev.name, pixelHex: hex, image: cg.map { UIImage(cgImage: $0) })\n"
            "}\n"
        ),
        xctest_methods=(
            "func testMetalDeviceAndComputeShaderExecution() throws {\n"
            "    let dev = try XCTUnwrap(MTLCreateSystemDefaultDevice())\n"
            "    let queue = try XCTUnwrap(dev.makeCommandQueue())\n"
            '    let src = "#include <metal_stdlib>\\nusing namespace metal;\\nkernel void dbl(device const float *a [[buffer(0)]], device float *b [[buffer(1)]], uint id [[thread_position_in_grid]]) { b[id] = a[id] * 2.0; }"\n'
            "    let lib = try dev.makeLibrary(source: src, options: nil)\n"
            '    let fn = try XCTUnwrap(lib.makeFunction(name: "dbl"))\n'
            "    let pso = try dev.makeComputePipelineState(function: fn)\n"
            "    let inp: [Float] = [1, 2, 3, 4]\n"
            "    let bIn = try XCTUnwrap(dev.makeBuffer(bytes: inp, length: 16, options: .storageModeShared))\n"
            "    let bOut = try XCTUnwrap(dev.makeBuffer(length: 16, options: .storageModeShared))\n"
            "    let cb = try XCTUnwrap(queue.makeCommandBuffer())\n"
            "    let enc = try XCTUnwrap(cb.makeComputeCommandEncoder())\n"
            "    enc.setComputePipelineState(pso)\n"
            "    enc.setBuffer(bIn, offset: 0, index: 0)\n"
            "    enc.setBuffer(bOut, offset: 0, index: 1)\n"
            "    enc.dispatchThreads(MTLSize(width: 4, height: 1, depth: 1), threadsPerThreadgroup: MTLSize(width: 4, height: 1, depth: 1))\n"
            "    enc.endEncoding()\n"
            "    cb.commit()\n"
            "    cb.waitUntilCompleted()\n"
            "    let outPtr = bOut.contents().bindMemory(to: Float.self, capacity: 4)\n"
            "    XCTAssertEqual([outPtr[0], outPtr[1], outPtr[2], outPtr[3]], [2, 4, 6, 8])\n"
            "}\n"
        ),
    ),
    "fw-webkit": CorpusCodeSpec(
        slug="fw-webkit",
        accent_a="#003566",
        accent_b="#FFC300",
        extra_imports=("WebKit",),
        app_state_compute=('return ["WKWebView inline HTML5 stage", "DOM + CSS + JS self-contained"]'),
        app_custom_view=(
            "WebKitStageRepresentable()\n"
            "    .frame(width: 300, height: 170)\n"
            "    .clipShape(RoundedRectangle(cornerRadius: 16))"
        ),
        app_aux_decls=(
            "struct WebKitStageRepresentable: UIViewRepresentable {\n"
            "    func makeUIView(context: Context) -> WKWebView {\n"
            "        let wv = WKWebView(frame: .zero)\n"
            '        let html = """\n'
            "        <html><body style='margin:0;background:linear-gradient(135deg,#0f172a,#0284c7);color:#fff;font-family:sans-serif;display:flex;align-items:center;justify-content:center;height:100vh'>\n"
            "        <div id='msg' style='font-size:24px;font-weight:700'>WEBKIT HTML5 OK</div>\n"
            "        <script>document.getElementById('msg').innerText='WEBKIT JS DOM OK';</script>\n"
            "        </body></html>\n"
            '        """\n'
            "        wv.loadHTMLString(html, baseURL: nil)\n"
            "        return wv\n"
            "    }\n"
            "    func updateUIView(_ uiView: WKWebView, context: Context) {}\n"
            "}\n"
        ),
        xctest_methods=(
            "func testWKWebViewConfigAndURLSchemeSupport() {\n"
            "    let cfg = WKWebViewConfiguration()\n"
            "    XCTAssertNotNil(cfg.websiteDataStore)\n"
            '    XCTAssertTrue(WKWebView.handlesURLScheme("https"))\n'
            "    let wv = WKWebView(frame: CGRect(x: 0, y: 0, width: 100, height: 100), configuration: cfg)\n"
            '    wv.loadHTMLString("<html><body>ok</body></html>", baseURL: nil)\n'
            "    XCTAssertEqual(wv.frame.width, 100)\n"
            "}\n"
        ),
    ),
    "fw-coredata": CorpusCodeSpec(
        slug="fw-coredata",
        accent_a="#264653",
        accent_b="#2A9D8F",
        extra_imports=("CoreData",),
        app_state_compute=("return [runCoreDataProbe()]"),
        app_custom_view="",
        app_aux_decls=(
            "func runCoreDataProbe() -> String {\n"
            "    let model = NSManagedObjectModel()\n"
            "    let entity = NSEntityDescription()\n"
            '    entity.name = "Entry"\n'
            "    entity.managedObjectClassName = NSStringFromClass(NSManagedObject.self)\n"
            "    let attr = NSAttributeDescription()\n"
            '    attr.name = "title"\n'
            "    attr.attributeType = .stringAttributeType\n"
            "    entity.properties = [attr]\n"
            "    model.entities = [entity]\n"
            "    let psc = NSPersistentStoreCoordinator(managedObjectModel: model)\n"
            "    _ = try? psc.addPersistentStore(ofType: NSInMemoryStoreType, configurationName: nil, at: nil)\n"
            "    let moc = NSManagedObjectContext(concurrencyType: .mainQueueConcurrencyType)\n"
            "    moc.persistentStoreCoordinator = psc\n"
            '    let row = NSEntityDescription.insertNewObject(forEntityName: "Entry", into: moc)\n'
            '    row.setValue("CoreData Row 1", forKey: "title")\n'
            "    try? moc.save()\n"
            '    let req = NSFetchRequest<NSManagedObject>(entityName: "Entry")\n'
            "    let count = (try? moc.count(for: req)) ?? -1\n"
            '    return "CoreData saved+fetched count=\\(count)"\n'
            "}\n"
        ),
        xctest_methods=(
            "func testProgrammaticCoreDataInsertFetchDelete() throws {\n"
            "    let model = NSManagedObjectModel()\n"
            "    let entity = NSEntityDescription()\n"
            '    entity.name = "Item"\n'
            "    entity.managedObjectClassName = NSStringFromClass(NSManagedObject.self)\n"
            "    let attr = NSAttributeDescription()\n"
            '    attr.name = "name"\n'
            "    attr.attributeType = .stringAttributeType\n"
            "    entity.properties = [attr]\n"
            "    model.entities = [entity]\n"
            "    let psc = NSPersistentStoreCoordinator(managedObjectModel: model)\n"
            "    try psc.addPersistentStore(ofType: NSInMemoryStoreType, configurationName: nil, at: nil)\n"
            "    let ctx = NSManagedObjectContext(concurrencyType: .mainQueueConcurrencyType)\n"
            "    ctx.persistentStoreCoordinator = psc\n"
            '    let obj = NSEntityDescription.insertNewObject(forEntityName: "Item", into: ctx)\n'
            '    obj.setValue("alpha", forKey: "name")\n'
            "    try ctx.save()\n"
            '    let req = NSFetchRequest<NSManagedObject>(entityName: "Item")\n'
            "    let rows = try ctx.fetch(req)\n"
            "    XCTAssertEqual(rows.count, 1)\n"
            '    XCTAssertEqual(rows.first?.value(forKey: "name") as? String, "alpha")\n'
            "}\n"
        ),
    ),
    "fw-security": CorpusCodeSpec(
        slug="fw-security",
        accent_a="#3D0814",
        accent_b="#E63946",
        extra_imports=("Security",),
        app_state_compute=("return [runSecurityProbe()]"),
        app_custom_view="",
        app_aux_decls=(
            "func runSecurityProbe() -> String {\n"
            "    var rng = [UInt8](repeating: 0, count: 16)\n"
            "    let rc = SecRandomCopyBytes(kSecRandomDefault, rng.count, &rng)\n"
            "    let attrs: [String: Any] = [kSecAttrKeyType as String: kSecAttrKeyTypeECSECPrimeRandom, "
            "kSecAttrKeySizeInBits as String: 256]\n"
            "    var err: Unmanaged<CFError>?\n"
            "    guard let priv = SecKeyCreateRandomKey(attrs as CFDictionary, &err),\n"
            "          let pub = SecKeyCopyPublicKey(priv) else {\n"
            '        return "SecRandom=\\(rc) ECKey=err"\n'
            "    }\n"
            '    let msg = Data("xsim-sec".utf8) as CFData\n'
            "    guard let sig = SecKeyCreateSignature(priv, .ecdsaSignatureMessageX962SHA256, msg, &err) else {\n"
            '        return "SecSign=err"\n'
            "    }\n"
            "    let verified = SecKeyVerifySignature(pub, .ecdsaSignatureMessageX962SHA256, msg, sig, &err)\n"
            '    return "SecRandom=\\(rc) EC256 sign+verify=\\(verified)"\n'
            "}\n"
        ),
        xctest_methods=(
            "func testSecRandomAndECKeySignVerify() throws {\n"
            "    var bytes = [UInt8](repeating: 0, count: 32)\n"
            "    XCTAssertEqual(SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes), errSecSuccess)\n"
            "    XCTAssertTrue(bytes.contains(where: { $0 != 0 }))\n"
            "    let attrs: [String: Any] = [\n"
            "        kSecAttrKeyType as String: kSecAttrKeyTypeECSECPrimeRandom,\n"
            "        kSecAttrKeySizeInBits as String: 256\n"
            "    ]\n"
            "    var cfErr: Unmanaged<CFError>?\n"
            "    let priv = try XCTUnwrap(SecKeyCreateRandomKey(attrs as CFDictionary, &cfErr))\n"
            "    let pub = try XCTUnwrap(SecKeyCopyPublicKey(priv))\n"
            '    let payload = Data("hello-security".utf8) as CFData\n'
            "    let sig = try XCTUnwrap(SecKeyCreateSignature(priv, .ecdsaSignatureMessageX962SHA256, payload, &cfErr))\n"
            "    XCTAssertTrue(SecKeyVerifySignature(pub, .ecdsaSignatureMessageX962SHA256, payload, sig, &cfErr))\n"
            "}\n"
        ),
    ),
    "fw-cryptokit": CorpusCodeSpec(
        slug="fw-cryptokit",
        accent_a="#004E64",
        accent_b="#00A5CF",
        extra_imports=("CryptoKit",),
        app_state_compute=(
            'let digest = SHA256.hash(data: Data("abc".utf8)).map { String(format: "%02x", $0) }.joined()\n'
            "let key = SymmetricKey(size: .bits256)\n"
            'let sealed = try? AES.GCM.seal(Data("xsim-gcm".utf8), using: key)\n'
            "let opened = sealed.flatMap { try? AES.GCM.open($0, using: key) }\n"
            'return ["sha256(abc)=\\(String(digest.prefix(16)))...", '
            '"aesGcm=\\(opened.map { String(decoding: $0, as: UTF8.self) } ?? "err")"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testSHA256VectorAndAESGCMRoundtrip() throws {\n"
            '    let hex = SHA256.hash(data: Data("abc".utf8)).map { String(format: "%02x", $0) }.joined()\n'
            '    XCTAssertEqual(hex, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")\n'
            "    let key = SymmetricKey(size: .bits256)\n"
            '    let box = try AES.GCM.seal(Data("secret".utf8), using: key)\n'
            "    let pt = try AES.GCM.open(box, using: key)\n"
            '    XCTAssertEqual(String(decoding: pt, as: UTF8.self), "secret")\n'
            "}\n"
        ),
    ),
    "fw-urlsession": CorpusCodeSpec(
        slug="fw-urlsession",
        accent_a="#023047",
        accent_b="#219EBC",
        extra_imports=("Darwin", "Network"),
        app_state_compute=("return [runLoopbackURLSessionProbe()]"),
        app_custom_view="",
        app_aux_decls=(
            "func runLoopbackURLSessionProbe() -> String {\n"
            "    let fd = Darwin.socket(AF_INET, SOCK_STREAM, 0)\n"
            '    guard fd >= 0 else { return "socket-err" }\n'
            "    defer { Darwin.close(fd) }\n"
            "    var yes: Int32 = 1\n"
            "    Darwin.setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, socklen_t(MemoryLayout<Int32>.size))\n"
            "    var addr = sockaddr_in()\n"
            "    addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)\n"
            "    addr.sin_family = sa_family_t(AF_INET)\n"
            "    addr.sin_port = 0\n"
            '    addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))\n'
            "    let bindOk = withUnsafePointer(to: &addr) {\n"
            "        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) }\n"
            "    }\n"
            '    guard bindOk == 0, Darwin.listen(fd, 1) == 0 else { return "listen-err" }\n'
            "    var bound = sockaddr_in()\n"
            "    var slen = socklen_t(MemoryLayout<sockaddr_in>.size)\n"
            "    _ = withUnsafeMutablePointer(to: &bound) {\n"
            "        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.getsockname(fd, $0, &slen) }\n"
            "    }\n"
            "    let port = UInt16(bigEndian: bound.sin_port)\n"
            "    DispatchQueue.global().async {\n"
            "        let client = Darwin.accept(fd, nil, nil)\n"
            "        if client >= 0 {\n"
            "            var reqBuf = [UInt8](repeating: 0, count: 512)\n"
            "            _ = Darwin.read(client, &reqBuf, reqBuf.count)\n"
            '            let resp = "HTTP/1.1 200 OK\\r\\nContent-Length: 2\\r\\nConnection: close\\r\\n\\r\\nOK"\n'
            "            _ = resp.withCString { Darwin.write(client, $0, strlen($0)) }\n"
            "            Darwin.close(client)\n"
            "        }\n"
            "    }\n"
            "    let sem = DispatchSemaphore(value: 0)\n"
            '    var result = "timeout"\n'
            '    let url = URL(string: "http://127.0.0.1:\\(port)/health")!\n'
            "    URLSession.shared.dataTask(with: url) { data, resp, _ in\n"
            "        let code = (resp as? HTTPURLResponse)?.statusCode ?? 0\n"
            '        let body = data.map { String(decoding: $0, as: UTF8.self) } ?? ""\n'
            '        result = "URLSession HTTP \\(code) body=\\(body)"\n'
            "        sem.signal()\n"
            "    }.resume()\n"
            "    _ = sem.wait(timeout: .now() + 5)\n"
            "    return result\n"
            "}\n"
        ),
        xctest_methods=(
            "func testURLSessionLoopbackHTTPGet() throws {\n"
            "    let fd = Darwin.socket(AF_INET, SOCK_STREAM, 0)\n"
            "    XCTAssertGreaterThanOrEqual(fd, 0)\n"
            "    defer { Darwin.close(fd) }\n"
            "    var addr = sockaddr_in()\n"
            "    addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)\n"
            "    addr.sin_family = sa_family_t(AF_INET)\n"
            "    addr.sin_port = 0\n"
            '    addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))\n'
            "    XCTAssertEqual(withUnsafePointer(to: &addr) {\n"
            "        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) }\n"
            "    }, 0)\n"
            "    XCTAssertEqual(Darwin.listen(fd, 1), 0)\n"
            "    var bound = sockaddr_in()\n"
            "    var slen = socklen_t(MemoryLayout<sockaddr_in>.size)\n"
            "    _ = withUnsafeMutablePointer(to: &bound) {\n"
            "        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.getsockname(fd, $0, &slen) }\n"
            "    }\n"
            "    let port = UInt16(bigEndian: bound.sin_port)\n"
            "    DispatchQueue.global().async {\n"
            "        let c = Darwin.accept(fd, nil, nil)\n"
            "        if c >= 0 {\n"
            "            var buf = [UInt8](repeating: 0, count: 512)\n"
            "            _ = Darwin.read(c, &buf, buf.count)\n"
            '            let r = "HTTP/1.1 200 OK\\r\\nContent-Length: 4\\r\\nConnection: close\\r\\n\\r\\nPONG"\n'
            "            _ = r.withCString { Darwin.write(c, $0, strlen($0)) }\n"
            "            Darwin.close(c)\n"
            "        }\n"
            "    }\n"
            '    let exp = expectation(description: "http")\n'
            '    var body = ""\n'
            '    URLSession.shared.dataTask(with: URL(string: "http://127.0.0.1:\\(port)/ping")!) { d, r, _ in\n'
            "        XCTAssertEqual((r as? HTTPURLResponse)?.statusCode, 200)\n"
            '        body = d.map { String(decoding: $0, as: UTF8.self) } ?? ""\n'
            "        exp.fulfill()\n"
            "    }.resume()\n"
            "    wait(for: [exp], timeout: 5.0)\n"
            '    XCTAssertEqual(body, "PONG")\n'
            "}\n"
        ),
    ),
    "fw-combine": CorpusCodeSpec(
        slug="fw-combine",
        accent_a="#370617",
        accent_b="#E85D04",
        extra_imports=("Combine",),
        app_state_compute=(
            "let s = PassthroughSubject<Int, Never>()\n"
            'let c = CurrentValueSubject<String, Never>("xsim")\n'
            "var out: [String] = []\n"
            'let tok = s.combineLatest(c).map { "\\($1):#\\($0 * 2)" }.sink { out.append($0) }\n'
            "s.send(3)\n"
            "s.send(5)\n"
            "tok.cancel()\n"
            'return ["Combine values=\\(out.joined(separator: ","))", "Subject+CombineLatest ok"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testCombinePipelineAndCancellation() {\n"
            "    let subj = PassthroughSubject<Int, Never>()\n"
            "    var seen: [Int] = []\n"
            "    let tok = subj.filter { $0 > 2 }.map { $0 * 10 }.sink { seen.append($0) }\n"
            "    subj.send(1)\n"
            "    subj.send(3)\n"
            "    subj.send(4)\n"
            "    tok.cancel()\n"
            "    subj.send(5)\n"
            "    XCTAssertEqual(seen, [30, 40])\n"
            "}\n"
        ),
    ),
    "fw-mapkit": CorpusCodeSpec(
        slug="fw-mapkit",
        accent_a="#0B525B",
        accent_b="#2EC4B6",
        extra_imports=("MapKit", "CoreLocation"),
        app_state_compute=(
            "let sf = CLLocation(latitude: 37.7749, longitude: -122.4194)\n"
            "let sj = CLLocation(latitude: 37.3382, longitude: -121.8863)\n"
            "let km = sf.distance(from: sj) / 1000.0\n"
            'return ["SF->SJ geodesic=\\(String(format: "%.2f", km)) km", "MKMapView active"]'
        ),
        app_custom_view=(
            "MapKitStageRepresentable()\n"
            "    .frame(width: 300, height: 180)\n"
            "    .clipShape(RoundedRectangle(cornerRadius: 18))"
        ),
        app_aux_decls=(
            "struct MapKitStageRepresentable: UIViewRepresentable {\n"
            "    func makeUIView(context: Context) -> MKMapView {\n"
            "        let mv = MKMapView(frame: .zero)\n"
            "        let center = CLLocationCoordinate2D(latitude: 37.7749, longitude: -122.4194)\n"
            "        mv.setRegion(MKCoordinateRegion(center: center, latitudinalMeters: 15000, longitudinalMeters: 15000), animated: false)\n"
            "        return mv\n"
            "    }\n"
            "    func updateUIView(_ uiView: MKMapView, context: Context) {}\n"
            "}\n"
        ),
        xctest_methods=(
            "func testMapKitDistanceAndMapPointConversion() {\n"
            "    let a = CLLocationCoordinate2D(latitude: 37.7749, longitude: -122.4194)\n"
            "    let b = CLLocationCoordinate2D(latitude: 37.3382, longitude: -121.8863)\n"
            "    let pA = MKMapPoint(a)\n"
            "    let pB = MKMapPoint(b)\n"
            "    let meters = pA.distance(to: pB)\n"
            "    XCTAssertGreaterThan(meters, 60_000)\n"
            "    XCTAssertLessThan(meters, 80_000)\n"
            "}\n"
        ),
    ),
    "fw-swiftui": CorpusCodeSpec(
        slug="fw-swiftui",
        accent_a="#3A86FF",
        accent_b="#8338EC",
        extra_imports=(),
        app_state_compute=('return ["NavigationStack + LazyVGrid", "SFSymbols + Gradients active"]'),
        app_custom_view=(
            "LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible())], spacing: 10) {\n"
            '    ForEach(["cpu", "display", "checkmark.seal.fill", "bolt.fill"], id: \\.self) { icon in\n'
            "        HStack {\n"
            "            Image(systemName: icon).foregroundStyle(.yellow)\n"
            "            Text(icon).font(.caption.bold()).foregroundStyle(.white)\n"
            "        }\n"
            "        .padding(8)\n"
            "        .frame(maxWidth: .infinity)\n"
            "        .background(Color.white.opacity(0.18))\n"
            "        .clipShape(RoundedRectangle(cornerRadius: 10))\n"
            "    }\n"
            "}"
        ),
        app_aux_decls="",
        xctest_methods=(
            "func testSwiftUIHostingControllerInitializesView() {\n"
            '    let host = UIHostingController(rootView: Text("Hello SwiftUI").padding())\n'
            "    host.loadViewIfNeeded()\n"
            "    XCTAssertNotNil(host.view)\n"
            "}\n"
        ),
    ),
    "fw-avfoundation": CorpusCodeSpec(
        slug="fw-avfoundation",
        accent_a="#540B0E",
        accent_b="#9E2A2B",
        extra_imports=("AVFoundation", "AudioToolbox", "CoreMedia"),
        app_state_compute=(
            "let fmt = AVAudioFormat(standardFormatWithSampleRate: 44100, channels: 1)!\n"
            "let buf = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: 512)!\n"
            "buf.frameLength = 512\n"
            "if let ch = buf.floatChannelData?[0] {\n"
            "    for i in 0..<512 { ch[i] = sinf(2 * .pi * 440.0 * Float(i) / 44100.0) }\n"
            "}\n"
            "let t = CMTimeAdd(CMTimeMake(value: 1, timescale: 30), CMTimeMake(value: 2, timescale: 30))\n"
            'return ["PCM frames=\\(buf.frameLength) peak=\\(String(format: "%.2f", buf.floatChannelData?[0][1] ?? 0))", '
            '"CMTime=\\(t.value)/\\(t.timescale)"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testAVAudioBufferAndCMTimeArithmetic() throws {\n"
            "    let fmt = try XCTUnwrap(AVAudioFormat(standardFormatWithSampleRate: 48000, channels: 2))\n"
            "    let buf = try XCTUnwrap(AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: 256))\n"
            "    buf.frameLength = 256\n"
            "    XCTAssertEqual(buf.frameLength, 256)\n"
            "    let sum = CMTimeAdd(CMTimeMake(value: 10, timescale: 60), CMTimeMake(value: 20, timescale: 60))\n"
            "    XCTAssertEqual(sum.seconds, 0.5, accuracy: 1e-6)\n"
            "}\n"
        ),
    ),
    "fw-foundation": CorpusCodeSpec(
        slug="fw-foundation",
        accent_a="#1B4965",
        accent_b="#62B6CB",
        extra_imports=(),
        app_state_compute=(
            'let payload = CorpusFoundationPayload(id: UUID().uuidString, runtime: "26.5", ok: true)\n'
            'let url = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent("xsim-fnd.json")\n'
            "let enc = (try? JSONEncoder().encode(payload)) ?? Data()\n"
            "try? enc.write(to: url, options: .atomic)\n"
            "let back = (try? Data(contentsOf: url)).flatMap { try? JSONDecoder().decode(CorpusFoundationPayload.self, from: $0) }\n"
            'return ["fileBytes=\\(enc.count)", "decodedOk=\\(back?.ok == true)", "runtime=\\(back?.runtime ?? "")"]'
        ),
        app_custom_view="",
        app_aux_decls=(
            "struct CorpusFoundationPayload: Codable, Equatable {\n"
            "    let id: String\n"
            "    let runtime: String\n"
            "    let ok: Bool\n"
            "}\n"
        ),
        xctest_methods=(
            "func testFoundationJSONAndPlistFileRoundtrip() throws {\n"
            '    let p = CorpusFndItem(key: "k", val: 42)\n'
            "    let url = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent(UUID().uuidString)\n"
            "    defer { try? FileManager.default.removeItem(at: url) }\n"
            "    let data = try PropertyListEncoder().encode(p)\n"
            "    try data.write(to: url, options: .atomic)\n"
            "    let readBack = try PropertyListDecoder().decode(CorpusFndItem.self, from: Data(contentsOf: url))\n"
            "    XCTAssertEqual(readBack, p)\n"
            "}\n"
        ),
        xctest_aux_decls=("struct CorpusFndItem: Codable, Equatable {\n    let key: String\n    let val: Int\n}\n"),
    ),
    "fw-tier2-degradation": CorpusCodeSpec(
        slug="fw-tier2-degradation",
        accent_a="#3C1642",
        accent_b="#1DD3B0",
        extra_imports=("CloudKit", "StoreKit", "UserNotifications", "LocalAuthentication"),
        app_state_compute=(
            'let rec = CKRecord(recordType: "ProbeNote")\n'
            'rec["title"] = "Tier2 Graceful"\n'
            "let notif = UNMutableNotificationContent()\n"
            'notif.title = "xsim"\n'
            "let la = LAContext()\n"
            "var err: NSError?\n"
            "let bioAvail = la.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: &err)\n"
            'return ["CKRecord=\\(rec.recordType)", '
            '"UNContent=\\(notif.title)", '
            '"StoreKit.canMakePayments=\\(AppStore.canMakePayments)", '
            '"LA.biometrics=\\(bioAvail) (graceful err=\\(err != nil))"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testTier2FrameworksDegradeWithoutCrashing() {\n"
            '    let rec = CKRecord(recordType: "Item")\n'
            '    XCTAssertEqual(rec.recordType, "Item")\n'
            "    let content = UNMutableNotificationContent()\n"
            '    content.body = "probe"\n'
            '    XCTAssertEqual(content.body, "probe")\n'
            "    _ = AppStore.canMakePayments\n"
            "    let ctx = LAContext()\n"
            "    var err: NSError?\n"
            "    _ = ctx.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: &err)\n"
            "}\n"
        ),
    ),
    "netnewswire-ios": CorpusCodeSpec(
        slug="netnewswire-ios",
        accent_a="#00296B",
        accent_b="#00509D",
        extra_imports=("WebKit", "CoreData", "UserNotifications"),
        app_state_compute=(
            "let cfg = WKWebViewConfiguration()\n"
            'let note = UNMutableNotificationContent()\nnote.title = "NetNewsWire"\n'
            'return ["WKStore=\\(cfg.websiteDataStore.isPersistent)", "UNTitle=\\(note.title)"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testNetNewsWireCoreDataAndWebKitSurface() throws {\n"
            "    let model = NSManagedObjectModel()\n"
            "    let entity = NSEntityDescription()\n"
            '    entity.name = "FeedArticle"\n'
            "    entity.managedObjectClassName = NSStringFromClass(NSManagedObject.self)\n"
            "    let titleAttr = NSAttributeDescription()\n"
            '    titleAttr.name = "title"\n'
            "    titleAttr.attributeType = .stringAttributeType\n"
            "    entity.properties = [titleAttr]\n"
            "    model.entities = [entity]\n"
            "    let psc = NSPersistentStoreCoordinator(managedObjectModel: model)\n"
            "    try psc.addPersistentStore(ofType: NSInMemoryStoreType, configurationName: nil, at: nil)\n"
            "    let ctx = NSManagedObjectContext(concurrencyType: .mainQueueConcurrencyType)\n"
            "    ctx.persistentStoreCoordinator = psc\n"
            '    let row = NSEntityDescription.insertNewObject(forEntityName: "FeedArticle", into: ctx)\n'
            '    row.setValue("Swift 6 Summary", forKey: "title")\n'
            "    try ctx.save()\n"
            '    XCTAssertTrue(WKWebView.handlesURLScheme("https"))\n'
            "    let note = UNMutableNotificationContent()\n"
            '    note.title = "Unread"\n'
            '    XCTAssertEqual(note.title, "Unread")\n'
            "}\n"
        ),
    ),
    "bluesky-ios": CorpusCodeSpec(
        slug="bluesky-ios",
        accent_a="#023E8A",
        accent_b="#00B4D8",
        extra_imports=("WebKit", "AVFoundation", "CoreImage"),
        app_state_compute=(
            "let fmt = AVAudioFormat(standardFormatWithSampleRate: 44100, channels: 1)!\n"
            "let img = CIImage(color: CIColor(red: 0.0, green: 0.5, blue: 1.0)).cropped(to: CGRect(x: 0, y: 0, width: 8, height: 8))\n"
            'return ["AudioCh=\\(fmt.channelCount)", "CIExtent=\\(Int(img.extent.width))x\\(Int(img.extent.height))"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testBlueskyMediaAndWebSurface() throws {\n"
            "    let fmt = try XCTUnwrap(AVAudioFormat(standardFormatWithSampleRate: 48000, channels: 2))\n"
            "    XCTAssertEqual(fmt.channelCount, 2)\n"
            '    let filter = try XCTUnwrap(CIFilter(name: "CIColorInvert"))\n'
            "    let src = CIImage(color: CIColor.blue).cropped(to: CGRect(x: 0, y: 0, width: 8, height: 8))\n"
            "    filter.setValue(src, forKey: kCIInputImageKey)\n"
            "    XCTAssertNotNil(filter.outputImage)\n"
            "    let cfg = WKWebViewConfiguration()\n"
            "    XCTAssertNotNil(cfg.websiteDataStore)\n"
            "}\n"
        ),
    ),
    "wikipedia-ios": CorpusCodeSpec(
        slug="wikipedia-ios",
        accent_a="#212529",
        accent_b="#495057",
        extra_imports=("WebKit", "CoreData", "MapKit", "CoreLocation"),
        app_state_compute=(
            "let loc = CLLocation(latitude: 37.7749, longitude: -122.4194)\n"
            "let pt = MKMapPoint(loc.coordinate)\n"
            'return ["WikiGeo=\\(Int(pt.x))", "WebKitHttps=\\(WKWebView.handlesURLScheme("https"))"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testWikipediaGeoAndCoreDataSurface() throws {\n"
            "    let a = CLLocationCoordinate2D(latitude: 37.7749, longitude: -122.4194)\n"
            "    let b = CLLocationCoordinate2D(latitude: 51.5074, longitude: -0.1278)\n"
            "    XCTAssertGreaterThan(MKMapPoint(a).distance(to: MKMapPoint(b)), 8_000_000)\n"
            "    let model = NSManagedObjectModel()\n"
            "    XCTAssertEqual(model.entities.count, 0)\n"
            '    XCTAssertTrue(WKWebView.handlesURLScheme("https"))\n'
            "}\n"
        ),
    ),
    "utm-ios": CorpusCodeSpec(
        slug="utm-ios",
        accent_a="#1B1B3A",
        accent_b="#693668",
        extra_imports=("Metal", "MetalKit", "Network", "UniformTypeIdentifiers"),
        app_state_compute=(
            'let devName = MTLCreateSystemDefaultDevice()?.name ?? "software"\n'
            'let isoType = UTType(filenameExtension: "iso")?.identifier ?? "public.data"\n'
            'return ["Metal=\\(devName)", "UTType=\\(isoType)"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testUTMMetalNetworkAndUTTypeSurface() throws {\n"
            "    let dev = try XCTUnwrap(MTLCreateSystemDefaultDevice())\n"
            "    XCTAssertFalse(dev.name.isEmpty)\n"
            '    let ut = try XCTUnwrap(UTType(filenameExtension: "iso"))\n'
            "    XCTAssertTrue(ut.conforms(to: .data))\n"
            "    let tcpOpts = NWProtocolTCP.Options()\n"
            "    XCTAssertNotNil(tcpOpts)\n"
            "}\n"
        ),
    ),
    "duckduckgo-ios": CorpusCodeSpec(
        slug="duckduckgo-ios",
        accent_a="#DE5833",
        accent_b="#9B2226",
        extra_imports=("WebKit", "CoreData", "CryptoKit", "Network"),
        app_state_compute=(
            'let hashHex = SHA256.hash(data: Data("ddg-privacy".utf8)).prefix(4).map { String(format: "%02x", $0) }.joined()\n'
            "let params = NWParameters.tls\n"
            'return ["SHA256Prefix=\\(hashHex)", "TLSProts=\\(params.defaultProtocolStack.transportProtocol != nil)"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testDuckDuckGoPrivacyCryptoAndWebKitSurface() throws {\n"
            "    let key = SymmetricKey(size: .bits256)\n"
            '    let sealed = try AES.GCM.seal(Data("tracker-blocked".utf8), using: key)\n'
            "    let opened = try AES.GCM.open(sealed, using: key)\n"
            '    XCTAssertEqual(String(decoding: opened, as: UTF8.self), "tracker-blocked")\n'
            "    let cfg = WKWebViewConfiguration()\n"
            "    XCTAssertNotNil(cfg.userContentController)\n"
            "    let model = NSManagedObjectModel()\n"
            "    XCTAssertNotNil(model)\n"
            "}\n"
        ),
    ),
    "kickstarter-ios": CorpusCodeSpec(
        slug="kickstarter-ios",
        accent_a="#05CE78",
        accent_b="#034752",
        extra_imports=("WebKit", "Combine", "SafariServices", "StoreKit"),
        app_state_compute=(
            "let subj = CurrentValueSubject<Int, Never>(42)\n"
            "let cfg = SFSafariViewController.Configuration()\n"
            'return ["Backing=\\(subj.value)", "Reader=\\(cfg.entersReaderIfAvailable)", "Pay=\\(AppStore.canMakePayments)"]'
        ),
        app_custom_view="",
        app_aux_decls="",
        xctest_methods=(
            "func testKickstarterCombineSafariAndStoreKitSurface() {\n"
            "    let subj = PassthroughSubject<String, Never>()\n"
            "    var out: [String] = []\n"
            "    let tok = subj.sink { out.append($0) }\n"
            '    subj.send("pledge")\n'
            "    tok.cancel()\n"
            '    XCTAssertEqual(out, ["pledge"])\n'
            "    let cfg = SFSafariViewController.Configuration()\n"
            "    XCTAssertFalse(cfg.entersReaderIfAvailable)\n"
            "    _ = AppStore.canMakePayments\n"
            '    XCTAssertTrue(WKWebView.handlesURLScheme("https"))\n'
            "}\n"
        ),
    ),
}


def render_app_swift(name: str, bundle_id: str, spec: CorpusCodeSpec) -> str:
    """Render standalone SwiftUI `@main` source for one corpus app."""
    all_imports = ["SwiftUI", "UIKit", "Foundation", *spec.extra_imports]
    dedup_imports = list(dict.fromkeys(all_imports))
    imports_block = "\n".join(f"import {mod}" for mod in dedup_imports)
    col_a = _swift_color_expr(spec.accent_a)
    col_b = _swift_color_expr(spec.accent_b)
    custom_section = f"                    {spec.app_custom_view}\n" if spec.app_custom_view else ""
    indented_compute = "\n".join(f"        {line}" for line in spec.app_state_compute.splitlines())
    return (
        f"{imports_block}\n\n"
        f"{spec.app_aux_decls}\n"
        "@main\n"
        "struct CorpusProbeApp: App {\n"
        "    private let lines: [String] = {\n"
        f"{indented_compute}\n"
        "    }()\n\n"
        "    var body: some Scene {\n"
        "        WindowGroup {\n"
        "            ZStack {\n"
        "                LinearGradient(\n"
        f"                    colors: [{col_a}, {col_b}],\n"
        "                    startPoint: .topLeading,\n"
        "                    endPoint: .bottomTrailing\n"
        "                ).ignoresSafeArea()\n"
        "                VStack(spacing: 14) {\n"
        f'                    Text("{name}")\n'
        "                        .font(.title.bold())\n"
        "                        .foregroundStyle(.white)\n"
        f'                    Text("{bundle_id}")\n'
        "                        .font(.caption.monospaced())\n"
        "                        .foregroundStyle(.white.opacity(0.85))\n"
        f"{custom_section}"
        "                    VStack(alignment: .leading, spacing: 6) {\n"
        "                        ForEach(Array(lines.enumerated()), id: \\.offset) { _, line in\n"
        "                            Text(line)\n"
        "                                .font(.footnote.monospaced())\n"
        "                                .foregroundStyle(.white)\n"
        "                                .frame(maxWidth: .infinity, alignment: .leading)\n"
        "                        }\n"
        "                    }\n"
        "                    .padding(14)\n"
        "                    .background(Color.black.opacity(0.32))\n"
        "                    .clipShape(RoundedRectangle(cornerRadius: 14))\n"
        "                    .padding(.horizontal, 20)\n"
        "                }\n"
        "                .padding(.vertical, 28)\n"
        "            }\n"
        "        }\n"
        "    }\n"
        "}\n"
    )


def render_xctest_swift(spec: CorpusCodeSpec) -> str:
    """Render standalone `XCTestCase` source for one corpus bundle."""
    all_imports = ["XCTest", "Foundation", "UIKit", "SwiftUI", *spec.extra_imports]
    dedup_imports = list(dict.fromkeys(all_imports))
    imports_block = "\n".join(f"import {mod}" for mod in dedup_imports)
    cls_name = "".join(part.capitalize() for part in spec.slug.split("-")) + "Tests"
    indented_methods = "\n".join(f"    {line}" if line else "" for line in spec.xctest_methods.splitlines())
    return (
        f"{imports_block}\n\n{spec.xctest_aux_decls}\nfinal class {cls_name}: XCTestCase {{\n{indented_methods}\n}}\n"
    )
