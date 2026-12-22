# Character data

apple-hfs/UCStringCompareData.h is the unmodified Apple table from [apple-oss-distributions/hfs, d1bac2f](https://github.com/apple-oss-distributions/hfs/blob/d1bac2f062e6e9c0dfcce302d9aacb10173d0eea/core/UCStringCompareData.h). Copyright (c) 2000-2002, 2005 Apple Inc. The file's own notice specifies the Apple Public Source License 2.0. See apple-hfs/APSL-2.0.txt for the license text. build.rs reads gLatinCaseFold and gLowerCaseTable as data. The Rust lookup and normalization algorithms are original. No Linux filesystem code is included.

hfs-ucd32.txt contains Unicode 3.2 decomposition and combining-class data from Python's unicodedata.ucd_3_2_0. See UNICODE-LICENSE.txt. Rebuild with python -I tools/unicode-data.py. The generator excludes the HFS+ exception ranges described in TN1150. Hangul decomposition is calculated algorithmically.
