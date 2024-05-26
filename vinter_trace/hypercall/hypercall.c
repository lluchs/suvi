// This file is licensed under GNU General Public License, version 2, because it reuses code from PANDA (https://github.com/panda-re/panda).
// You should have received a copy of the GNU General Public License
// along with this software.  If not, see <http://www.gnu.org/licenses/>.

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <inttypes.h>
#include <ctype.h>

// according to intel manual:
// "No existing or future CPU will return processor identification or feature information if the initial EAX value
// is in the range 40000000H to 4FFFFFFFH."
#define CPUID_HYPERCALL_MAGIC 0x40000000
#define CPUID_VINTER_SUCCESS_MAGIC 0x50000000
static volatile uint8_t global_value;

// based on https://github.com/panda-re/panda/blob/d2ee3d1bde15623813bcae1708eaa7d759cedd96/panda/plugins/recctrl/utils/recctrlu.c,
// we only support x64

static inline int hypercall(char *first, char *second)
{
	int magic = CPUID_HYPERCALL_MAGIC;
	int ret = -1;

	asm __volatile__(
		"mov %1, %%eax \t\n\
	 mov %2, %%rbx \t\n\
	 mov %3, %%rcx \t\n\
	 cpuid \t\n\
	 mov %%eax, %0 \t\n\
	"
		: "=g"(ret)										/* output operand */
		: "g"(magic), "g"(first), "g"(second)			/* input operands */
		: "rax", "rbx", "rcx" /* clobbered registers */ // rax instead of eax because in panda we write the return value to rax (and not eax)
	);

	if (ret != CPUID_VINTER_SUCCESS_MAGIC && isdigit(second[0]))
	{
		char *error = NULL;
		unsigned long value_long = strtoul(second, &error, 10);
		if (*error != '\0')
		{
			printf("expected a number but found %c (%02x)\n", *error, *error);
			return 1;
		}
		else if (value_long > 255)
		{
			printf("only checkpoint values up to 255 supported\n");
			return 1;
		}
		uint8_t value = (uint8_t)value_long;

		// key: ascii bytes "perm"
		asm __volatile__(
			"mov $0x6d726570, %%eax \t\n"
			"mov %1, %0 \t\n"
			: "=m"(global_value) /* output */
			: "r"(value)		 /* input */
			: "eax"				 /* clobbers */
		);

		ret = CPUID_VINTER_SUCCESS_MAGIC;
	}

	return ret == CPUID_VINTER_SUCCESS_MAGIC ? 0 : ret;
}

int main(int argc, char **argv)
{
	if (argc != 2 && argc != 3)
	{
		fprintf(stderr, "usage: hypercall <type> [<content>]\n");
		return 1;
	}

	int ret = hypercall(argv[1], argc == 3 ? argv[2] : "");
	// printf("hypercall returned %d\n", ret);

	char *toUppercaseArg = argv[1];
	if (strcasecmp(argv[1], "start") == 0 || strcasecmp(argv[1], "success") == 0 || strcasecmp(argv[1], "fail") == 0)
	{
		do
		{
			if (*toUppercaseArg >= 'a' && *toUppercaseArg <= 'z')
			{
				*toUppercaseArg -= 32; // uppercase
			}
			toUppercaseArg++;
		} while (*toUppercaseArg);
		printf("\nHYPERCALL %s\n", argv[1]);
	}

	return ret;
}
