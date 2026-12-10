| Driver | KFRC / LLVM cycles | KFRC / LLVM retired instructions | Share of net cycle gap¹ |
|---|---:|---:|---:|
| semver | 1.809× | 1.627× | 15.7% |
| serde_json | 1.650× | 1.545× | 13.2% |
| unicode-segmentation | 1.620× | 1.754× | 12.7% |
| httparse | 1.620× | 1.446× | 12.7% |
| base64 | 1.525× | 1.522× | 11.1% |
| hashbrown | 1.406× | 1.444× | 9.0% |
| itoa | 1.350× | 1.349× | 7.9% |
| shlex | 1.298× | 1.353× | 6.9% |
| percent-encoding | 1.254× | 1.275× | 6.0% |
| memchr | 1.210× | 1.223× | 5.0% |
| crc32fast | 1.166× | 2.380× | 4.1% |
| fastrand | 1.160× | 1.426× | 3.9% |
| ryu | 1.148× | 1.316× | 3.6% |
| flate2 | 1.006× | 1.001× | 0.2% |
| adler2 | 0.632× | 0.651× | -12.1% |

¹ The primary headline weights each driver equally in log space. Drivers faster than LLVM therefore offset some of the net gap. Bringing just the largest three ratios to parity, holding all others fixed, would move the suite from 1.2872× to 1.1588× LLVM. This is a counterfactual, not an attribution to any compiler pass.
