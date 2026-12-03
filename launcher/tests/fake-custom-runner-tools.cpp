#include <QCoreApplication>
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QTextStream>

int main(int argc, char** argv)
{
    QCoreApplication app(argc, argv);
    const auto args = app.arguments().mid(1);
    if (QFileInfo(app.applicationFilePath()).completeBaseName() == QLatin1String("git")) {
        if (args.contains(QStringLiteral("init")))
            return QDir().mkdir(QStringLiteral(".git")) ? 0 : 1;
        if (args.value(0) == QLatin1String("fetch"))
            return args.contains(QStringLiteral("https://github.com/fixture/victory.git")) && args.last() == QString(40, QLatin1Char('a')) ? 0 : 1;
        if (args.value(0) == QLatin1String("rev-parse")) {
            if (args.last().contains(QLatin1Char('{')))
                return 1;
            QTextStream(stdout) << QString(40, args.last().endsWith(QLatin1String(":")) ? QLatin1Char('b') : QLatin1Char('a')) << Qt::endl;
            return 0;
        }
        return args.value(0) == QLatin1String("clean") || (args.value(0) == QLatin1String("checkout") && args.last() == QString(40, QLatin1Char('a'))) ? 0 : 1;
    }
    if (args.value(0) != QLatin1String("build") || !args.contains(QStringLiteral("--locked")))
        return 1;
    const int target = args.indexOf(QStringLiteral("--target-dir"));
    if (target < 0 || QDir::cleanPath(QDir::fromNativeSeparators(args.value(target + 1))) != QDir::cleanPath(QDir::fromNativeSeparators(qEnvironmentVariable("CARGO_TARGET_DIR"))))
        return 1;
    const QString dir = QDir(args.value(target + 1)).filePath(QStringLiteral("x86_64-pc-windows-msvc/release"));
    if (!QDir().mkpath(dir))
        return 1;
    const QString exe = QDir(dir).filePath(QStringLiteral("victory.exe"));
#ifdef Q_OS_WIN
    return QFile::copy(app.applicationFilePath(), exe) ? 0 : 1;
#else
    QByteArray bytes(90, '\0');
    bytes.replace(0, 2, "MZ");
    bytes[60] = 64;
    bytes.replace(64, 6, QByteArray("PE\0\0\x64\x86", 6));
    bytes[86] = 2;
    bytes[88] = 0x0b;
    bytes[89] = 2;
    QFile file(exe);
    return file.open(QIODevice::WriteOnly) && file.write(bytes) == bytes.size() ? 0 : 1;
#endif
}
