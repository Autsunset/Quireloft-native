from pathlib import Path


def document_names(folder: Path) -> list[str]:
    """列出当前目录中的文档，按文件名排序。"""
    return sorted(path.name for path in folder.iterdir() if path.is_file())


if __name__ == "__main__":
    for name in document_names(Path(__file__).parent):
        print(name)
