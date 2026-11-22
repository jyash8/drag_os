from PIL import Image
import numpy as np

# Load /tmp/verify_shots/captured_qemu.png
im = Image.open('/tmp/verify_shots/captured_qemu.png')
arr = np.array(im)
print('Shape:', arr.shape)

# Let's inspect rows from top to bottom
for y in range(0, arr.shape[0], 50):
    row = arr[y, :, :]
    nonzeros = np.count_nonzero(row)
    unique = len(np.unique(row.reshape(-1, 3), axis=0))
    print(f'Row y={y}: nonzeros={nonzeros}, unique_colors={unique}, sample={row[row.shape[0]//2]}')

