"""Joins openFDA files into one document: join_fda.py ZIP_FOLDER OUTPUT MAX_BYTES"""
import glob
import sys
import zipfile

folder, output, limit = sys.argv[1], sys.argv[2], int(sys.argv[3])
size = files = 0
with open(output, "wb") as out:
    for path in sorted(glob.glob(folder + "/*.zip")):
        archive = zipfile.ZipFile(path)
        info = archive.infolist()[0]
        if size + info.file_size > limit:
            continue
        data = archive.read(info)
        first = data.index(b'"results": [') + len(b'"results": [')
        last = data.rindex(b"]")
        size += out.write(b"," if files else data[:first])
        size += out.write(data[first:last].rstrip())
        files += 1
    size += out.write(b"\n  ]\n}\n")
print(files, "files joined,", size, "bytes")
